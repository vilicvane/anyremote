#Requires -Version 7.0
param(
 [Parameter(Mandatory)][string]$Out,
 [string]$Binary=(Join-Path (Split-Path $PSScriptRoot -Parent) 'target\release\anyremote-app-client.exe'),
 [string]$Title='AnyRemote - Edge Browser'
)
$ErrorActionPreference='Stop'
$repo=Split-Path $PSScriptRoot -Parent
$exe=(Resolve-Path -LiteralPath $Binary).Path
if(Test-Path -LiteralPath $Out){throw 'Use a fresh client output directory'}
$null=New-Item -ItemType Directory -Path $Out
$output=(Resolve-Path -LiteralPath $Out).Path
$token=Join-Path $repo 'artifacts\app-demo-20261001-01\session-token.txt'
if(-not(Test-Path -LiteralPath $token)){throw 'Lab token file missing'}
# Let the user focus the new window. Do not activate or inject host input.
if(-not ('LabImeClientLauncher' -as [type])){
 Add-Type @'
using System;using System.Text;using System.ComponentModel;using System.Runtime.InteropServices;
public static class LabImeClientLauncher {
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
$arguments=@('--vm','027e6e7d-f556-4fe7-8f75-f117f18c4428','--service','b8f17f92-eba9-4ed8-871f-93601ed34276','--token-file',$token,'--out',$output,'--window-title',$Title)
$clientPid=[LabImeClientLauncher]::Start($exe,$arguments,$repo)
$record=@{pid=$clientPid;out=$output;binary=$exe;sha256=(Get-FileHash $exe).Hash;title=$Title}
$record|ConvertTo-Json|Set-Content (Join-Path $output 'launch.json')
$record
