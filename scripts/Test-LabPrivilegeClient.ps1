#Requires -Version 7.0
param([Parameter(Mandatory)][string]$Record,[Parameter(Mandatory)][string]$Fixture,[Parameter(Mandatory)][string]$Out,[switch]$Baseline)
$ErrorActionPreference='Stop'
. "$PSScriptRoot/LabEnvironment.ps1"
. "$PSScriptRoot/LabNetworkArguments.ps1"
. "$PSScriptRoot/LabIsolatedClient.ps1"
$run=Get-Content $Record -Raw|ConvertFrom-Json;Use-LabRecord $run
$fixtureRecord=Get-Content $Fixture -Raw|ConvertFrom-Json
if(Test-Path $Out){throw 'Fresh evidence directory required'}
$Out=(New-Item -ItemType Directory $Out).FullName
$viewer=[IsolatedViewer]::new($run.client_binary,((Get-LabClientTransportArguments $run.network_record)+' --out "'+$Out+'" --frameless'),$PSScriptRoot)
$root=0;$results=[Collections.Generic.List[object]]::new()
function State {try{Get-Content "$Out/client-status.json" -Raw|ConvertFrom-Json}catch{$null}}
function WaitState([scriptblock]$condition){
 $w=[IO.FileSystemWatcher]::new($Out);$w.EnableRaisingEvents=$true;$end=[DateTime]::UtcNow.AddSeconds(20)
 try{while($true){
  $s=State;if($s-and(&$condition $s)){return $s}
  $left=[int]($end-[DateTime]::UtcNow).TotalMilliseconds
  if($left-le0){$s|ConvertTo-Json -Depth 18|Set-Content "$Out/timeout.json";throw "State deadline: $condition"}
  $null=$w.WaitForChanged([IO.WatcherChangeTypes]::All,$left)
 }}finally{$w.Dispose()}
}
function GuestState {
 $script=@'
. C:\AnyRemoteLab\scripts\thirdparty-window-diagnostics-v2.ps1
@{root=(Get-Content '__ROOT__' -Raw|ConvertFrom-Json);child=(Get-Content '__CHILD__' -Raw|ConvertFrom-Json);window=[LabWindows]::Read(__HWND__)}
'@
 & "$PSScriptRoot/Invoke-LabInteractiveTask.ps1" -Script $script.Replace('__ROOT__',$fixtureRecord.root.state_file).Replace('__CHILD__',$fixtureRecord.child.state_file).Replace('__HWND__',[string]$fixtureRecord.window.Hwnd)
}
function GuestPointer {
 $script=@'
Add-Type @"
using System;using System.Runtime.InteropServices;
public static class CaptureState {
 [StructLayout(LayoutKind.Sequential)] struct Rect {public int L,T,R,B;}
 [StructLayout(LayoutKind.Sequential)] struct Gui {public uint Size,Flags;public IntPtr Active,Focus,Capture,Menu,Move,Caret;public Rect Rect;}
 [DllImport("user32.dll")] static extern uint GetWindowThreadProcessId(IntPtr h,out uint pid);
 [DllImport("user32.dll",SetLastError=true)] static extern bool GetGUIThreadInfo(uint id,ref Gui info);
 [DllImport("user32.dll")] static extern short GetAsyncKeyState(int key);
 public static object Read(long h,uint expected){uint pid;var tid=GetWindowThreadProcessId((IntPtr)h,out pid);if(pid!=expected)throw new Exception("Fixture identity changed");var g=new Gui{Size=(uint)Marshal.SizeOf<Gui>()};if(!GetGUIThreadInfo(tid,ref g))throw new System.ComponentModel.Win32Exception();return new{capture=g.Capture.ToInt64(),move=g.Move.ToInt64(),moving=(g.Flags&2)!=0,left=GetAsyncKeyState(1)&32768,control=GetAsyncKeyState(17)&32768};}
}
"@
[CaptureState]::Read(__HWND__,__PID__)
'@
 & "$PSScriptRoot/Invoke-LabInteractiveTask.ps1" -Elevated -Script $script.Replace('__HWND__',[string]$fixtureRecord.child.state.hwnd).Replace('__PID__',[string]$fixtureRecord.child.pid)
}
function ClickControl([long]$local,$rect,$guest,$surface){
 $s=State;$r=[IsolatedViewer]::ClientOn($viewer.Name,$local)
 $x=($rect[0]+$rect[2])/2-$guest.window.ClientX;$y=($rect[1]+$rect[3])/2-$guest.window.ClientY
 if($surface){$x-=$surface.rect[0];$y-=$surface.rect[1];$fw=$surface.rect[2]-$surface.rect[0];$fh=$surface.rect[3]-$surface.rect[1];$avail=$r.Bottom}
 else{$fw=$s.width;$fh=$s.height;$avail=$r.Bottom-([IsolatedViewer]::GetDpiForWindow([IntPtr]$local)*78/96)}
 $scale=[Math]::Min($r.Right/$fw,$avail/$fh)
 $x=[int](($r.Right-$fw*$scale)/2+$x*$scale);$y=[int](($avail-$fh*$scale)/2+$y*$scale)
 $null=[IsolatedViewer]::ClickOn($viewer.Name,$local,$x,$y)
}
function Key([long]$hwnd,[int]$vk,[int]$scan,[bool]$down){
 $message=if($down){0x100}else{0x101};$flags=if($down){1L}else{0xc0000001L}
 $null=[IsolatedViewer]::SendOn($viewer.Name,$hwnd,$message,$vk,($flags-bor($scan-shl16)))
}
function Result([string]$name,$evidence){$results.Add(@{case=$name;passed=$true;evidence=$evidence});$results|ConvertTo-Json -Depth 15|Set-Content "$Out/results.json"}
try{
 $s=WaitState {param($s)$s.connected-and$s.viewport_ready}
 $root=[IsolatedViewer]::Find($viewer.Name,$viewer.Pid)
 $guest=GuestState
 $initialCommits=$guest.child.commits
 if($guest.root.integrity-ne8192-or$guest.child.integrity-ne$fixtureRecord.child.state.integrity-or$guest.child.integrity-notin@(8192,12288)-or$run.host.ready.session.process_token.integrity.rid-ne8192){throw 'Unexpected fixture integrity'}
 Result 'mixed-integrity-processes' @{root=$guest.root;child=$guest.child;host=$run.host.ready.session.process_token}
 ClickControl $root $guest.root.button $guest $null
 $s=WaitState {param($s)@($s.surfaces|Where-Object {$_.pid-eq$fixtureRecord.child.pid-and$_.ready}).Count-eq1-and-not$s.window.enabled}
 $surface=@($s.surfaces|Where-Object pid -eq $fixtureRecord.child.pid)[0]
 $null=WaitState {param($s)@([IsolatedViewer]::WindowsOn($viewer.Name,$viewer.Pid)|Where-Object Owner -eq $root).Count-eq1}
 $child=([IsolatedViewer]::WindowsOn($viewer.Name,$viewer.Pid)|Where-Object Owner -eq $root|Select-Object -First 1).Hwnd
 Result 'elevated-modal-captured' $surface
 $guest=GuestState
 ClickControl $child $guest.child.edit $guest $surface
 Key $child 0x11 0x1d $true;Key $child 0x41 0x1e $true;Key $child 0x41 0x1e $false;Key $child 0x11 0x1d $false
 foreach($pair in @(@(0x41,0x1e),@(0x42,0x30),@(0x43,0x2e))){Key $child $pair[0] $pair[1] $true;Key $child $pair[0] $pair[1] $false}
 ClickControl $child $guest.child.button $guest $surface
 $s=WaitState {param($s)@($s.surfaces|Where-Object {$_.pid-eq$fixtureRecord.child.pid-and$_.title-like("*commits "+($initialCommits+1))}).Count-eq1}
 $guest=GuestState
 if($guest.child.text-cne'abc'-or$guest.child.commits-ne($initialCommits+1)){throw ('High APP did not receive text/button: '+($guest.child|ConvertTo-Json -Compress))}
 Result 'raw-keys-and-click-reach-high-process' $guest.child
 # A real stream of moves, paced by DWM refresh rather than waiting for a new
 # remote image after every step. Record carrier movement before sending UP.
 $surface=@((State).surfaces|Where-Object pid -eq $fixtureRecord.child.pid)[0]
 $generation=$surface.key.generation
 $x=[int](150*$surface.dpi/96);$y=[int](16*$surface.dpi/96)
 $null=[IsolatedViewer]::SendOn($viewer.Name,$child,0x201,1,($x-bor($y-shl16)))
 $null=WaitState {param($s)$s.pointer_state.held}
 $samples=[IsolatedViewer]::MotionOn($viewer.Name,$viewer.Pid,$child,$x,$y,180)
 $samples|ConvertTo-Json -Depth 5|Set-Content "$Out/continuous-motion.json"
 $during=State
 $null=[IsolatedViewer]::SendOn($viewer.Name,$child,0x202,0,($x-bor($y-shl16)))
 $s=WaitState {param($s)-not$s.pointer_state.held-and@($s.surfaces|Where-Object{$_.pid-eq$fixtureRecord.child.pid-and$_.ready}).Count-eq1}
 $surface=@($s.surfaces|Where-Object pid -eq $fixtureRecord.child.pid)[0]
 $positions=@($samples|ForEach-Object {"$($_.Bounds.Left),$($_.Bounds.Top)"}|Select-Object -Unique).Count
 $lastChange=0.0;$longest=0.0;$previous=''
 foreach($sample in $samples){$pos="$($sample.Bounds.Left),$($sample.Bounds.Top)";if($pos-ne$previous){$longest=[Math]::Max($longest,$sample.Milliseconds-$lastChange);$lastChange=$sample.Milliseconds;$previous=$pos}}
 $longest=[Math]::Max($longest,$samples[-1].Milliseconds-$lastChange)
 $measurement=@{positions_while_moving=$positions;duration_ms=$samples[-1].Milliseconds;longest_stationary_ms=$longest;before_generation=$generation;after_generation=$surface.key.generation;held_before_up=$during.pointer_state.held;integrity=$guest.child.integrity}
 $measurement|ConvertTo-Json|Set-Content "$Out/motion-summary.json"
 if(-not$Baseline-and($positions-lt20-or$longest-gt300-or$surface.key.generation-ne$generation-or-not$during.pointer_state.held)){throw ('Continuous movement failed: '+($measurement|ConvertTo-Json -Compress))}
 Result $(if($Baseline){'baseline-motion-measurement'}else{'continuous-caption-motion'}) $measurement
 if(-not$Baseline){
  $normal=$surface.rect
  $normalClient=[IsolatedViewer]::ClientOn($viewer.Name,$child)
  foreach($iteration in 1..2){
   $r=[IsolatedViewer]::ClientOn($viewer.Name,$child)
   $scale=$r.Right/($surface.rect[2]-$surface.rect[0])
   $null=[IsolatedViewer]::ClickOn($viewer.Name,$child,($r.Right-70*$surface.dpi/96*$scale),(16*$surface.dpi/96*$scale))
   $s=WaitState {param($s)@($s.surfaces|Where-Object{$_.pid-eq$fixtureRecord.child.pid-and$_.ready-and$_.maximized}).Count-eq1}
   $surface=@($s.surfaces|Where-Object pid -eq $fixtureRecord.child.pid)[0]
   $work=[IsolatedViewer]::WorkOn($viewer.Name,$root)
   $null=WaitState {param($s)$b=(@([IsolatedViewer]::WindowsOn($viewer.Name,$viewer.Pid)|Where-Object Hwnd -eq $child))[0].Bounds;$b.Left-ge$work.Left-and$b.Top-eq$work.Top-and$b.Right-le$work.Right-and$b.Bottom-le$work.Bottom-and($b.Right-$b.Left)-gt1000}
   $bounds=(@([IsolatedViewer]::WindowsOn($viewer.Name,$viewer.Pid)|Where-Object Hwnd -eq $child))[0].Bounds
   Result "maximize-contained-$iteration" @{work=$work;carrier=$bounds;surface=$surface}
   $r=[IsolatedViewer]::ClientOn($viewer.Name,$child);$scale=$r.Right/($surface.rect[2]-$surface.rect[0])
   $null=[IsolatedViewer]::ClickOn($viewer.Name,$child,($r.Right-70*$surface.dpi/96*$scale),(16*$surface.dpi/96*$scale))
   $s=WaitState {param($s)@($s.surfaces|Where-Object{$_.pid-eq$fixtureRecord.child.pid-and$_.ready-and-not$_.maximized}).Count-eq1}
   $surface=@($s.surfaces|Where-Object pid -eq $fixtureRecord.child.pid)[0]
   if(($surface.rect-join',')-ne($normal-join',')){throw 'Restore did not preserve normal window placement'}
   $null=WaitState {param($s)$r=[IsolatedViewer]::ClientOn($viewer.Name,$child);$r.Right-eq$normalClient.Right-and$r.Bottom-eq$normalClient.Bottom}
   Result "restore-placement-$iteration" $surface
  }
 }
 $before=$surface.rect
 $x=[int](150*$surface.dpi/96);$y=[int](16*$surface.dpi/96)
 $null=[IsolatedViewer]::SendOn($viewer.Name,$child,0x201,1,($x-bor($y-shl16)))
 $null=WaitState {param($s)$s.pointer_state.held}
 $null=[IsolatedViewer]::SendOn($viewer.Name,$child,0x200,1,(($x+60)-bor(($y+40)-shl16)))
 # Leave the button down until a new geometry/frame has reached the client.
 # An immediate UP used to miss the hide/focus-loss cancellation during dragging.
 $s=WaitState {param($s)$s.pointer_state.held-and@($s.surfaces|Where-Object{$_.pid-eq$fixtureRecord.child.pid-and$_.ready-and($_.rect[0]-ne$before[0]-or$_.rect[1]-ne$before[1])}).Count-eq1}
 $middle=@($s.surfaces|Where-Object pid -eq $fixtureRecord.child.pid)[0].rect
 if(-not@([IsolatedViewer]::WindowsOn($viewer.Name,$viewer.Pid)|Where-Object Hwnd -eq $child).Count){throw 'Dragging carrier was hidden/recreated'}
 $null=[IsolatedViewer]::SendOn($viewer.Name,$child,0x200,1,(($x+35)-bor(($y+25)-shl16)))
 $s=WaitState {param($s)$s.pointer_state.held-and@($s.surfaces|Where-Object{$_.pid-eq$fixtureRecord.child.pid-and$_.ready-and($_.rect[0]-ne$middle[0]-or$_.rect[1]-ne$middle[1])}).Count-eq1}
 $null=[IsolatedViewer]::SendOn($viewer.Name,$child,0x202,0,($x-bor($y-shl16)))
 $s=WaitState {param($s)-not$s.pointer_state.held-and@($s.surfaces|Where-Object{$_.pid-eq$fixtureRecord.child.pid-and$_.ready-and($_.rect[0]-ne$before[0]-or$_.rect[1]-ne$before[1])}).Count-eq1}
 $surface=@($s.surfaces|Where-Object pid -eq $fixtureRecord.child.pid)[0]
 Result 'admin-native-caption-drag' @{before=$before;after=$surface.rect;pointer=$s.pointer_state}
 # A genuine focus-loss message must cancel the elevated native move loop and
 # release its physical button, then permit another press on the same window.
 $beforeCancel=$surface.rect
 $null=[IsolatedViewer]::SendOn($viewer.Name,$child,0x201,1,($x-bor($y-shl16)))
 $null=WaitState {param($s)$s.pointer_state.held}
 $null=[IsolatedViewer]::SendOn($viewer.Name,$child,0x200,1,(($x+25)-bor(($y+20)-shl16)))
 $null=WaitState {param($s)$s.pointer_state.held-and@($s.surfaces|Where-Object{$_.pid-eq$fixtureRecord.child.pid-and$_.ready-and($_.rect[0]-ne$beforeCancel[0]-or$_.rect[1]-ne$beforeCancel[1])}).Count-eq1}
 # Read a report written by the fixture itself. Launching an interactive
 # observer during the gesture can steal focus and cancel the very drag we test.
 $reply=& "$PSScriptRoot/Invoke-LabVmRequest.ps1" -Action guestInvoke -Arguments @{script=("Get-Content '"+$fixtureRecord.child.state_file+"' -Raw")}
 $captured=$reply.output|ConvertFrom-Json
 $captured|ConvertTo-Json|Set-Content "$Out/capture-before-cancel.json"
 if(-not$captured.left_down-or-not$captured.moving-or$captured.capture-ne$fixtureRecord.child.state.hwnd){throw 'Cancellation test did not reach the elevated native move loop'}
 $null=[IsolatedViewer]::SendOn($viewer.Name,$child,0x8,0,0)
 $s=WaitState {param($s)-not$s.pointer_state.held-and$s.keyboard_state.synchronized}
 $physical=GuestPointer
 if($physical.left-or$physical.control-or$physical.capture-or$physical.moving){throw 'Cancelled elevated gesture left physical input/capture held'}
 Result 'admin-drag-focus-loss-cancels-and-releases' @{pointer=$s.pointer_state;before=$captured;after=$physical}
 $s=WaitState {param($s)@($s.surfaces|Where-Object{$_.pid-eq$fixtureRecord.child.pid-and$_.ready}).Count-eq1}
 $surface=@($s.surfaces|Where-Object pid -eq $fixtureRecord.child.pid)[0]
 $guest=GuestState;ClickControl $child $guest.child.edit $guest $surface
 Key $child 0x11 0x1d $true;Key $child 0x41 0x1e $true;Key $child 0x41 0x1e $false;Key $child 0x11 0x1d $false
 Key $child 0x5a 0x2c $true;Key $child 0x5a 0x2c $false
 $guest=GuestState;if($guest.child.text-cne'z'){throw 'Elevated input did not recover after cancellation'}
 Result 'admin-input-after-drag-cancellation' $guest.child
 # Close using the real native caption's pixels, not a privileged WM_CLOSE test hook.
 $r=[IsolatedViewer]::ClientOn($viewer.Name,$child)
 $null=[IsolatedViewer]::ClickOn($viewer.Name,$child,($r.Right-25*$surface.dpi/96),(16*$surface.dpi/96))
 $s=WaitState {param($s)$s.surfaces.Count-eq0-and$s.window.enabled-and$s.viewport_ready}
 Result 'close-admin-window-restores-medium-owner' @{window=$s.window;keyboard=$s.keyboard_state;pointer=$s.pointer_state}
 $guest=GuestState;ClickControl $root $guest.root.edit $guest $null
 Key $root 0x11 0x1d $true;Key $root 0x41 0x1e $true;Key $root 0x41 0x1e $false;Key $root 0x11 0x1d $false
 Key $root 0x58 0x2d $true;Key $root 0x58 0x2d $false
 $guest=GuestState;if($guest.root.text-cne'x'){throw 'Medium APP did not resume input'}
 Result 'medium-input-after-modal' $guest.root
}finally{
 if(-not$root){$root=[IsolatedViewer]::Find($viewer.Name,$viewer.Pid)}
 if($root){$null=[IsolatedViewer]::SendOn($viewer.Name,$root,0x10,0,0)}
 $p=Get-Process -Id $viewer.Pid -ErrorAction SilentlyContinue
 if($p-and-not$p.WaitForExit(10000)){throw 'Hidden client did not stop'}
 $viewer.Dispose()
}
$results|Select-Object case,passed
