# Deliver mouse messages to the real VM viewer. It forwards native SendInput to
# Edge; no WM_SYSCOMMAND is sent to the source for the caption-button checks.
param([int]$ClientPid,[long]$ClientWindow,[long]$SourceWindow,[string]$StatusPath)
$ErrorActionPreference='Stop'
if($env:COMPUTERNAME -cne 'ANYREMOTE-LAB'){throw 'Dedicated VM only'}
. C:\AnyRemoteLab\scripts\thirdparty-window-diagnostics-v2.ps1
Add-Type @'
using System;using System.IO;using System.Threading;using System.Runtime.InteropServices;
public sealed class CaptionTest:IDisposable {
 readonly FileSystemWatcher watcher;readonly AutoResetEvent ready=new AutoResetEvent(false);
 public CaptionTest(string path){watcher=new FileSystemWatcher(Path.GetDirectoryName(path),Path.GetFileName(path));watcher.Changed+=(_,e)=>ready.Set();watcher.Created+=(_,e)=>ready.Set();watcher.Renamed+=(_,e)=>ready.Set();watcher.EnableRaisingEvents=true;}
 public void Wait(int ms)=>ready.WaitOne(ms);
 public void Dispose(){watcher.Dispose();ready.Dispose();}
 [DllImport("user32.dll")] public static extern bool IsZoomed(IntPtr h);
 [DllImport("user32.dll")] public static extern bool IsIconic(IntPtr h);
 [DllImport("user32.dll")] public static extern IntPtr SetThreadDpiAwarenessContext(IntPtr c);
 [DllImport("user32.dll")] static extern IntPtr SendMessageTimeoutW(IntPtr h,uint m,UIntPtr w,IntPtr l,uint flags,uint timeout,out UIntPtr r);
 public static long Send(long h,uint m,ulong w,long l){UIntPtr r;if(SendMessageTimeoutW(new IntPtr(h),m,new UIntPtr(w),new IntPtr(l),3,2000,out r)==IntPtr.Zero)throw new Exception("Window message deadline");return (long)r.ToUInt64();}
 public static long Point(int x,int y)=>(long)((uint)(ushort)x|((uint)(ushort)y<<16));
 public static void Click(long h,int x,int y){var p=Point(x,y);Send(h,0x200,0,p);Send(h,0x201,1,p);Send(h,0x202,0,p);}
}
'@
$watch=[CaptionTest]::new($StatusPath)
$dpi=[CaptionTest]::SetThreadDpiAwarenessContext([IntPtr](-4))
$steps=[Collections.Generic.List[object]]::new()
function Read-Status {try{Get-Content $StatusPath -Raw|ConvertFrom-Json}catch{$null}}
function Wait-State([string]$Mode,[string]$Name){
 $clock=[Diagnostics.Stopwatch]::StartNew()
 while($true){
  $s=Read-Status
  $local=if([CaptionTest]::IsIconic([IntPtr]$ClientWindow)){'minimized'}elseif([CaptionTest]::IsZoomed([IntPtr]$ClientWindow)){'maximized'}else{'normal'}
  $source=if([CaptionTest]::IsIconic([IntPtr]$SourceWindow)){'minimized'}elseif([CaptionTest]::IsZoomed([IntPtr]$SourceWindow)){'maximized'}else{'normal'}
  $ready=$s -and $local -eq $Mode -and $source -eq $Mode -and $s.window.mode -eq $Mode -and $s.window.applied_layout_generation -eq $s.viewport.request_generation -and -not $s.pointer_state.held
  if($Mode -ne 'minimized'){$ready=$ready -and $s.viewport_ready -and $s.width -eq $s.viewport.physical_width -and $s.height -eq $s.viewport.physical_height}
  if($ready){$steps.Add(@{name=$Name;elapsed_ms=$clock.ElapsedMilliseconds;status=$s;client=[LabWindows]::Read($ClientWindow)});return}
  $left=12000-[int]$clock.ElapsedMilliseconds
  if($left -le 0){throw "Caption deadline: $Name local=$local source=$source"}
  $watch.Wait($left)
 }
}
function Click-RemoteCaption([int]$Hit){
 $s=Read-Status;$source=[LabWindows]::Read($SourceWindow);$viewer=[LabWindows]::Read($ClientWindow)
 $found=$null
 # Ask the source's own hit testing; do not guess where its custom buttons lie.
 :rows for($y=12;$y -lt [Math]::Min(90,$source.Client.Bottom);$y+=8){
  for($x=$source.Client.Right-24;$x -gt [Math]::Max(0,$source.Client.Right-400);$x-=8){
   $hitResult=[CaptionTest]::Send($SourceWindow,0x84,0,[CaptionTest]::Point(($source.ClientX+$x),($source.ClientY+$y)))
   if($hitResult -eq $Hit){$found=@($x,$y);break rows}
  }
 }
 if(-not $found){throw "Source caption hit $Hit not found"}
 $height=$viewer.Client.Bottom-[Math]::Round(54*$viewer.Dpi/96)
 $scale=[Math]::Min($viewer.Client.Right/$s.width,$height/$s.height)
 $w=[Math]::Floor($s.width*$scale);$h=[Math]::Floor($s.height*$scale)
 $x=[int](($viewer.Client.Right-$w)/2+$found[0]*$scale);$y=[int](($height-$h)/2+$found[1]*$scale)
 [CaptionTest]::Click($ClientWindow,$x,$y)
}
try {
 if(([LabWindows]::Read($ClientWindow)).Pid -ne $ClientPid){throw 'Viewer identity changed'}
 Wait-State normal initial
 Click-RemoteCaption 9
 Wait-State maximized remote-button-maximize-without-further-input
 Click-RemoteCaption 9
 Wait-State normal remote-button-restore-without-further-input
 Click-RemoteCaption 8
 Wait-State minimized remote-button-minimize-without-further-input
 $null=[CaptionTest]::Send($ClientWindow,0x112,0xF120,0)
 Wait-State normal local-taskbar-restore
 @{success=$true;steps=$steps.ToArray()}
}catch{@{success=$false;error=$_.Exception.Message;status=(Read-Status);steps=$steps.ToArray()}}
finally{$watch.Dispose();$null=[CaptionTest]::SetThreadDpiAwarenessContext($dpi)}
