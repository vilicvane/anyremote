# Runs inside the dedicated VM. Native window commands exercise the real viewer.
param([int]$ClientPid,[long]$ClientWindow,[long]$SourceWindow=66774,[string]$StatusPath,[switch]$AllowDpiScaling,[switch]$NativeFrame)
$ErrorActionPreference='Stop'
if($env:COMPUTERNAME -cne 'ANYREMOTE-LAB'){throw 'Dedicated VM only'}
. C:\AnyRemoteLab\scripts\thirdparty-window-diagnostics-v2.ps1
Add-Type @'
using System;using System.IO;using System.Threading;using System.Runtime.InteropServices;
public sealed class StateWatch:IDisposable {
 readonly FileSystemWatcher watcher;readonly AutoResetEvent ready=new AutoResetEvent(false);
 public StateWatch(string path){watcher=new FileSystemWatcher(Path.GetDirectoryName(path),Path.GetFileName(path));watcher.Changed+=(_,e)=>ready.Set();watcher.Created+=(_,e)=>ready.Set();watcher.Renamed+=(_,e)=>ready.Set();watcher.EnableRaisingEvents=true;}
 public bool Wait(int ms)=>ready.WaitOne(ms);
 public void Dispose(){watcher.Dispose();ready.Dispose();}
 [DllImport("user32.dll")] public static extern bool IsZoomed(IntPtr h);
 [DllImport("user32.dll")] public static extern bool IsIconic(IntPtr h);
 [DllImport("user32.dll",SetLastError=true)] static extern IntPtr SendMessageTimeoutW(IntPtr h,uint m,UIntPtr w,IntPtr l,uint flags,uint timeout,out UIntPtr r);
 public static void Command(long h,uint cmd){UIntPtr r;if(SendMessageTimeoutW(new IntPtr(h),0x112,new UIntPtr(cmd),IntPtr.Zero,3,2000,out r)==IntPtr.Zero)throw new Exception("Window command deadline");}
}
'@
$watch=[StateWatch]::new($StatusPath)
$steps=[Collections.Generic.List[object]]::new()
function Wait-View([string]$Name,[string]$Mode){
 $clock=[Diagnostics.Stopwatch]::StartNew()
 while($true){
  $s=$null;try{$s=Get-Content $StatusPath -Raw|ConvertFrom-Json}catch{}
  $localMode=if([StateWatch]::IsIconic([IntPtr]$ClientWindow)){'minimized'}elseif([StateWatch]::IsZoomed([IntPtr]$ClientWindow)){'maximized'}else{'normal'}
  $sourceMode=if([StateWatch]::IsIconic([IntPtr]$SourceWindow)){'minimized'}elseif([StateWatch]::IsZoomed([IntPtr]$SourceWindow)){'maximized'}else{'normal'}
  $ready=$s -and $localMode -eq $Mode -and $sourceMode -eq $Mode -and $s.window.mode -eq $Mode -and $s.window.applied_layout_generation -eq $s.viewport.request_generation
  if($Mode -ne 'minimized'){
   $ratio=if($AllowDpiScaling -and $s){$s.geometry.actual_dpi/$s.viewport.client_dpi}else{1}
   $ready=$ready -and $s.viewport_ready -and $s.width -eq [Math]::Round($s.viewport.physical_width*$ratio) -and $s.height -eq [Math]::Round($s.viewport.physical_height*$ratio)
  }
  if($ready){
   $w=[LabWindows]::Read($ClientWindow)
   if($NativeFrame -and $Mode -ne 'minimized' -and (-not $s.window.system_caption -or $w.Title -cne $s.window.title)){throw 'Native caption did not map to viewer'}
   $steps.Add(@{name=$Name;local_mode=$localMode;source_mode=$sourceMode;client=$w;status=$s})
   return $w
  }
  $left=12000-[int]$clock.ElapsedMilliseconds
  if($left -le 0){throw ('Window state deadline: '+$Name+' local='+$localMode+' source='+$sourceMode+' status='+($s|ConvertTo-Json -Depth 7 -Compress))}
  $null=$watch.Wait($left)
 }
}
try {
 if((Get-Process -Id $ClientPid).Id -ne ([LabWindows]::Read($ClientWindow)).Pid){throw 'Viewer identity changed'}
 $baseline=Wait-View initial normal
 [StateWatch]::Command($ClientWindow,0xF030);$null=Wait-View local-maximize maximized
 [StateWatch]::Command($ClientWindow,0xF020);$null=Wait-View local-minimize minimized
 [StateWatch]::Command($ClientWindow,0xF120);$null=Wait-View restore-maximized maximized
 [StateWatch]::Command($ClientWindow,0xF120);$restored=Wait-View restore-normal normal
 if(($baseline.Bounds|ConvertTo-Json -Compress) -ne ($restored.Bounds|ConvertTo-Json -Compress)){throw 'Normal placement did not restore'}
 [StateWatch]::Command($SourceWindow,0xF030);$null=Wait-View remote-maximize maximized
 [StateWatch]::Command($SourceWindow,0xF020);$null=Wait-View remote-minimize minimized
 [StateWatch]::Command($ClientWindow,0xF120);$null=Wait-View taskbar-restore-maximized maximized
 [StateWatch]::Command($SourceWindow,0xF120);$null=Wait-View remote-restore normal
 for($i=0;$i -lt 3;$i++){
  [StateWatch]::Command($ClientWindow,0xF030);$null=Wait-View "cycle-$i-max" maximized
  [StateWatch]::Command($ClientWindow,0xF120);$null=Wait-View "cycle-$i-normal" normal
 }
 @{success=$true;steps=$steps.ToArray()}
}catch{@{success=$false;error=$_.Exception.Message;steps=$steps.ToArray()}}
finally{$watch.Dispose()}
