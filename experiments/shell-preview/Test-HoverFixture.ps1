# VM-only UI acceptance harness. Run inside ordinary session 1 after deploying hover_fixture.exe and preview.bmp.
param(
    [string]$Directory = 'C:\AnyRemoteLab\shell-hover-20261011',
    [string]$Bitmap = 'C:\AnyRemoteLab\shell-hover-20261011\preview.bmp',
    [int]$ExistingPid = 0,
    [long]$ExistingStartTicks = 0,
    [string]$ExistingLog = '',
    [switch]$FocusOnClick
)
$ErrorActionPreference = 'Stop'
if ($env:COMPUTERNAME -cne 'ANYREMOTE-LAB') { throw 'Dedicated VM only' }
if ((Get-Process -Id $PID).SessionId -ne 1) { throw 'Run in ordinary interactive session 1' }

Add-Type @'
using System;
using System.Collections.Generic;
using System.Runtime.InteropServices;
using System.Text;
public static class HoverNative {
 [StructLayout(LayoutKind.Sequential)] public struct Rect { public int Left,Top,Right,Bottom; }
 [StructLayout(LayoutKind.Sequential)] public struct Point { public int X,Y; }
 [StructLayout(LayoutKind.Sequential)] struct Mouse { public int dx,dy; public uint mouseData,dwFlags,time; public UIntPtr extra; }
 [StructLayout(LayoutKind.Explicit)] struct InputUnion { [FieldOffset(0)] public Mouse mouse; }
 [StructLayout(LayoutKind.Sequential)] struct Input { public uint type; public InputUnion data; }
 public class Window { public long hwnd; public string name,kind; public int[] rect; public bool visible,iconic,foreground; }
 delegate bool EnumProc(IntPtr hwnd, IntPtr param);
 [DllImport("user32.dll")] static extern bool EnumWindows(EnumProc proc, IntPtr param);
 [DllImport("user32.dll")] static extern uint GetWindowThreadProcessId(IntPtr hwnd,out uint pid);
 [DllImport("user32.dll",CharSet=CharSet.Unicode)] static extern int GetClassName(IntPtr hwnd,StringBuilder text,int count);
 [DllImport("user32.dll",CharSet=CharSet.Unicode)] static extern int GetWindowText(IntPtr hwnd,StringBuilder text,int count);
 [DllImport("user32.dll")] static extern bool GetWindowRect(IntPtr hwnd,out Rect rect);
 [DllImport("user32.dll")] static extern bool GetClientRect(IntPtr hwnd,out Rect rect);
 [DllImport("user32.dll")] static extern IntPtr GetDC(IntPtr hwnd);
 [DllImport("user32.dll")] static extern int ReleaseDC(IntPtr hwnd,IntPtr dc);
 [DllImport("gdi32.dll")] static extern uint GetPixel(IntPtr dc,int x,int y);
 [DllImport("user32.dll")] public static extern IntPtr SetThreadDpiAwarenessContext(IntPtr context);
 [DllImport("user32.dll")] public static extern bool IsWindowVisible(IntPtr hwnd);
 [DllImport("user32.dll")] public static extern bool IsIconic(IntPtr hwnd);
 [DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow();
 [DllImport("user32.dll")] public static extern IntPtr WindowFromPoint(Point point);
 [DllImport("user32.dll")] public static extern bool GetCursorPos(out Point point);
 [DllImport("user32.dll")] static extern short GetAsyncKeyState(int key);
 [DllImport("user32.dll")] public static extern int GetSystemMetrics(int metric);
 [DllImport("user32.dll",SetLastError=true)] static extern uint SendInput(uint count,Input[] input,int size);
 [DllImport("user32.dll",SetLastError=true)] public static extern bool PostMessage(IntPtr hwnd,uint message,IntPtr word,IntPtr value);
 public static Window[] Windows(int target) {
  var result=new List<Window>();
  EnumWindows((h,p)=>{uint pid;GetWindowThreadProcessId(h,out pid);if(pid!=(uint)target)return true;
   var c=new StringBuilder(256);var n=new StringBuilder(512);GetClassName(h,c,c.Capacity);GetWindowText(h,n,n.Capacity);
   Rect r;GetWindowRect(h,out r);result.Add(new Window{hwnd=h.ToInt64(),name=n.ToString(),kind=c.ToString(),rect=new[]{r.Left,r.Top,r.Right,r.Bottom},visible=IsWindowVisible(h),iconic=IsIconic(h),foreground=h==GetForegroundWindow()});return true;
  },IntPtr.Zero);return result.ToArray();
 }
 public static void Move(int x,int y) {
  int left=GetSystemMetrics(76),top=GetSystemMetrics(77),width=GetSystemMetrics(78),height=GetSystemMetrics(79);
  Send(0x8000|0x4000|1,(int)Math.Round((x-left)*65535.0/(width-1)),(int)Math.Round((y-top)*65535.0/(height-1)));
 }
 public static void Down(){Send(2,0,0);} public static void Up(){Send(4,0,0);} public static void RightDown(){Send(8,0,0);} public static void RightUp(){Send(16,0,0);}
 static void Send(uint flags,int x,int y){var input=new Input{type=0,data=new InputUnion{mouse=new Mouse{dx=x,dy=y,dwFlags=flags}}};if(SendInput(1,new[]{input},Marshal.SizeOf(typeof(Input)))!=1)throw new Exception("SendInput failed "+Marshal.GetLastWin32Error());}
 public static bool LeftHeld(){return GetAsyncKeyState(1)<0;}
 public static uint AppPixel(long hwnd) {
  var previous=SetThreadDpiAwarenessContext(new IntPtr(-4));
  try {var h=new IntPtr(hwnd);Rect r;if(!GetClientRect(h,out r))throw new Exception("GetClientRect failed");
   var dc=GetDC(h);try{return GetPixel(dc,(r.Right-r.Left)/2,74);}finally{ReleaseDC(h,dc);}
  } finally {SetThreadDpiAwarenessContext(previous);}
 }
}
'@

$id = [guid]::NewGuid().ToString('N')
$out = Join-Path $Directory ('acceptance-' + $id)
$null = New-Item -ItemType Directory -Path $out
$log = Join-Path $out 'commands.jsonl'
$exe = Join-Path $Directory 'hover_fixture.exe'
$cases = [Collections.Generic.List[object]]::new()
$process = $null
$startedTicks = 0L
$closed = $false
$failure = $null
$originalPointer = [HoverNative+Point]::new()
$null = [HoverNative]::GetCursorPos([ref]$originalPointer)

function Events {
    if (-not (Test-Path -LiteralPath $log)) { return @() }
    $stream = [IO.File]::Open($log,[IO.FileMode]::Open,[IO.FileAccess]::Read,[IO.FileShare]::ReadWrite)
    try {
        $reader=[IO.StreamReader]::new($stream)
        @($reader.ReadToEnd().Split("`n") | Where-Object { $_.Trim() } | ForEach-Object { try { $_ | ConvertFrom-Json -ErrorAction Stop } catch {} })
    } finally { $stream.Dispose() }
}
function Wait-Case([string]$Name,[scriptblock]$Predicate,[int]$Milliseconds=10000) {
    $watch=[Diagnostics.Stopwatch]::StartNew()
    while ($watch.ElapsedMilliseconds -lt $Milliseconds) {
        $value=& $Predicate
        if ($value) { return $value }
        if ($process -and $process.HasExited) { throw "Fixture exited while waiting for $Name" }
        # Explicit acceptance observation; no such polling exists in the client.
        Start-Sleep -Milliseconds 40
    }
    throw "Diagnostic deadline: $Name"
}
function Snapshot([string]$Name) {
    if($Name -eq '02-hover-open') {
        Add-Type -AssemblyName System.Drawing
        $dpiContext=[HoverNative]::SetThreadDpiAwarenessContext([IntPtr](-4))
        try {
            $left=[HoverNative]::GetSystemMetrics(76);$top=[HoverNative]::GetSystemMetrics(77)
            $width=[HoverNative]::GetSystemMetrics(78);$height=[HoverNative]::GetSystemMetrics(79)
            $image=[Drawing.Bitmap]::new($width,$height);$graphics=[Drawing.Graphics]::FromImage($image)
            try {$graphics.CopyFromScreen($left,$top,0,0,$image.Size);$image.Save((Join-Path $out 'hover.png'),[Drawing.Imaging.ImageFormat]::Png)} finally {$graphics.Dispose();$image.Dispose()}
            @{origin=@($left,$top);size=@($width,$height)}|ConvertTo-Json|Set-Content (Join-Path $out 'hover-screen.json')
        } finally {$null=[HoverNative]::SetThreadDpiAwarenessContext($dpiContext)}
    }
    $row=@{case=$Name;utc=[DateTime]::UtcNow.ToString('o');windows=@([HoverNative]::Windows($process.Id));events=@(Events)}
    $cases.Add($row)
    $row | ConvertTo-Json -Depth 15 | Set-Content -LiteralPath (Join-Path $out ($Name+'.json'))
}
function OwnWindow([string]$Class) {
    @([HoverNative]::Windows($process.Id) | Where-Object kind -eq $Class) | Select-Object -First 1
}
function Move-ToButton { [HoverNative]::Move([int](($button.rect[0]+$button.rect[2])/2),[int](($button.rect[1]+$button.rect[3])/2)) }
function Click { [HoverNative]::Down(); Start-Sleep -Milliseconds 35; [HoverNative]::Up() }
function Wait-Command([string]$Name,[int]$From) {
    Wait-Case $Name {
        $events=@(Events)
        for($i=$From;$i -lt $events.Count;$i++) {
            if (($events[$i] -is [string] -and $events[$i] -eq $Name) -or $events[$i].PSObject.Properties.Name -contains $Name) { return $events[$i] }
        }
        $null
    }
}
function Test-DiagonalRoutes($Popup) {
    $fromX=[int](($button.rect[0]+$button.rect[2])/2)
    $fromY=[int](($button.rect[1]+$button.rect[3])/2)
    $destinationY=[int]($Popup.rect[3]-8)
    $paths=[Collections.Generic.List[object]]::new()
    foreach($side in @('left','right')) {
        Move-ToButton
        $first=@(Events).Count
        $destinationX=if($side-eq'left'){[int]($Popup.rect[0]+8)}else{[int]($Popup.rect[2]-9)}
        $points=[Collections.Generic.List[object]]::new()
        for($step=1;$step-le16;$step++) {
            $x=[int][Math]::Round($fromX+($destinationX-$fromX)*$step/16.0)
            $y=[int][Math]::Round($fromY+($destinationY-$fromY)*$step/16.0)
            [HoverNative]::Move($x,$y)
            # Let the UI observe each route point. This pacing belongs only to
            # the acceptance driver; the product must retain by geometry alone.
            Start-Sleep -Milliseconds 40
            $shown=OwnWindow 'AnyRemoteShellVideoFlyout'
            $points.Add(@{x=$x;y=$y;visible=$shown.visible;hwnd=$shown.hwnd})
            if(-not$shown.visible-or$shown.hwnd-ne$Popup.hwnd){throw "Diagonal $side route dismissed the flyout at ($x,$y)"}
        }
        $edges=@((Events)|Select-Object -Skip $first)
        if(@($edges|Where-Object{$_-is[string]-and($_-eq'Blur'-or$_-eq'Open')}).Count){throw "Diagonal $side route closed or reopened the flyout"}
        $paths.Add(@{side=$side;from=@($fromX,$fromY);destination=@($destinationX,$destinationY);points=$points})
    }
    $paths|ConvertTo-Json -Depth 8|Set-Content -LiteralPath (Join-Path $out 'diagonal-paths.json')
}

try {
    if($ExistingPid) {
        $process=Get-Process -Id $ExistingPid
        if($ExistingStartTicks -eq 0 -or $process.StartTime.ToUniversalTime().Ticks -ne $ExistingStartTicks -or $process.Path -ne $exe) { throw 'Existing fixture identity mismatch' }
        if(-not $ExistingLog){throw 'ExistingLog required with ExistingPid'}
        $log=$ExistingLog
    } else {
        $start=[Diagnostics.ProcessStartInfo]::new($exe)
        $start.UseShellExecute=$false;$start.RedirectStandardError=$true
        $start.ArgumentList.Add($Bitmap);$start.ArgumentList.Add($log)
        if($FocusOnClick){$start.ArgumentList.Add('--focus-on-click')}
        $process=[Diagnostics.Process]::Start($start);$errorRead=$process.StandardError.ReadToEndAsync()
    }
    $startedTicks=$process.StartTime.ToUniversalTime().Ticks
    $main=Wait-Case 'main window' { OwnWindow 'AnyRemoteShellPixelPreview' }
    [HoverNative]::Move(30,30)

    # Framework UIA runs in one hidden process, without activating a desktop window.
    $uiaCode=@'
Add-Type -AssemblyName UIAutomationClient
Add-Type -AssemblyName UIAutomationTypes
Add-Type 'using System;using System.Runtime.InteropServices;public static class HoverPrimaryBar{[DllImport("user32.dll",CharSet=CharSet.Unicode)]public static extern IntPtr FindWindow(string cls,string title);}'
$condition=New-Object System.Windows.Automation.PropertyCondition ([System.Windows.Automation.AutomationElement]::AutomationIdProperty), 'Appid: AnyRemote.Lab.ShellPreview.__PID__'
$watch=[Diagnostics.Stopwatch]::StartNew()
$lastBounds='';$stable=0
do {
 $bar=[HoverPrimaryBar]::FindWindow('Shell_TrayWnd',$null)
 $root=if($bar-ne[IntPtr]::Zero){[System.Windows.Automation.AutomationElement]::FromHandle($bar)}else{$null}
 $element=if($root){$root.FindFirst([System.Windows.Automation.TreeScope]::Descendants,$condition)}else{$null}
 if($element -and -not $element.Current.IsOffscreen) {
  $rect=$element.Current.BoundingRectangle
  $bounds=@([int]$rect.Left,[int]$rect.Top,[int]$rect.Right,[int]$rect.Bottom);$key=$bounds -join ',';if($key -eq $lastBounds){$stable++}else{$stable=0;$lastBounds=$key};if($stable -lt 3){Start-Sleep -Milliseconds 100;continue};@{id=$element.Current.AutomationId;name=$element.Current.Name;rect=$bounds}|ConvertTo-Json -Compress
  exit 0
 }
 Start-Sleep -Milliseconds 100
}while($watch.ElapsedMilliseconds -lt 10000)
throw 'Exact fixture taskbar AppID missing'
'@
    $uiaCode=$uiaCode.Replace('__PID__',[string]$process.Id)
    $uiaStart=[Diagnostics.ProcessStartInfo]::new('C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe')
    $uiaStart.UseShellExecute=$false;$uiaStart.CreateNoWindow=$true;$uiaStart.RedirectStandardOutput=$true;$uiaStart.RedirectStandardError=$true
    foreach($argument in @('-NoProfile','-NonInteractive','-WindowStyle','Hidden','-EncodedCommand',[Convert]::ToBase64String([Text.Encoding]::Unicode.GetBytes($uiaCode)))){$uiaStart.ArgumentList.Add($argument)}
    $uia=[Diagnostics.Process]::Start($uiaStart)
    $uiaOut=$uia.StandardOutput.ReadToEndAsync();$uiaErr=$uia.StandardError.ReadToEndAsync()
    if(-not $uia.WaitForExit(15000)){ $uia.Kill();throw 'UIA diagnostic timeout' }
    if($uia.ExitCode){throw $uiaErr.Result}
    $button=$uiaOut.Result | ConvertFrom-Json
    $button | ConvertTo-Json | Set-Content (Join-Path $out 'button.json')
    [HoverNative]::Move(32,32)
    $shield=Wait-Case 'verified visible shield' { $w=OwnWindow 'AnyRemoteTaskbarHoverShield';if($w.visible -and [string]::Join(',',$w.rect) -eq [string]::Join(',',$button.rect)){$w} }
    Snapshot '01-anchor'

    $before=@(Events).Count
    Move-ToButton
    $null=Wait-Command 'Open' $before
    $popup=Wait-Case 'visible video popup' {$w=OwnWindow 'AnyRemoteShellVideoFlyout';if($w.visible){$w}}
    $shadow=Wait-Case 'visible soft shadow' {$w=OwnWindow 'AnyRemoteShellVideoShadow';if($w.visible){$w}}
    if($shadow.rect[0] -ge $popup.rect[0] -or $shadow.rect[2] -le $popup.rect[2] -or $shadow.rect[3] -le $popup.rect[3]){throw 'Shadow does not extend beyond the preview'}
    $shadowPoint=[HoverNative+Point]::new();$shadowPoint.X=[int](($popup.rect[0]+$popup.rect[2])/2);$shadowPoint.Y=$popup.rect[3]+4
    $shadowHit=[HoverNative]::WindowFromPoint($shadowPoint).ToInt64()
    if($shadowHit -eq $shadow.hwnd){throw 'Shadow intercepted the pointer hit test'}
    @{shadow=$shadow;point=@($shadowPoint.X,$shadowPoint.Y);hit=$shadowHit;pass_through=$true}|ConvertTo-Json -Depth 5|Set-Content (Join-Path $out 'shadow-hit.json')
    Snapshot '02-hover-open'
    Test-DiagonalRoutes $popup
    Snapshot '02a-diagonal-routes'
    $x=[int](($popup.rect[0]+$popup.rect[2])/2);$y=[int](($popup.rect[1]+$popup.rect[3])/2)
    [HoverNative]::Move($x,$y)
    $before=@(Events).Count
    if($FocusOnClick){
        [HoverNative]::Down()
        $null=Wait-Case 'simulated remote activation while held' { @((Events)|Where-Object focus_on_press)|Select-Object -First 1 }
        # Allow the published activation to reach the UI; this is a diagnostic
        # observation bound, not a runtime batching or refresh delay.
        Start-Sleep -Milliseconds 150
        $held=OwnWindow 'AnyRemoteShellVideoFlyout'
        if(-not $held.visible -or (OwnWindow 'AnyRemoteShellPixelPreview').foreground){throw 'Remote activation cancelled a held preview click'}
        Snapshot '02b-focus-during-held-click'
        [HoverNative]::Up()
    }else{Click}
    $null=Wait-Case 'forwarded down and up' {
        $rows=@(Events) | Select-Object -Skip $before
        $downs=@($rows | Where-Object {$_.Button -and $_.Button.down})
        $ups=@($rows | Where-Object {$_.Button -and -not $_.Button.down})
        if($downs.Count -gt 0 -and $ups.Count -gt 0){$true}
    }
    Snapshot '03-popup-click'
    if($FocusOnClick){
        $edges=@((Events)|Select-Object -Skip $before)
        $up=-1;$cancel=-1
        for($i=0;$i-lt$edges.Count;$i++){
            if($up-lt0-and$edges[$i].Button-and-not$edges[$i].Button.down){$up=$i}
            if($cancel-lt0-and$edges[$i]-is[string]-and$edges[$i]-eq'Blur'){$cancel=$i}
        }
        if($up-lt0-or($cancel-ge0-and$cancel-lt$up)){throw 'Focus feedback cancelled the click before its release'}
        $null=Wait-Case 'owner activated after completed click' { $w=OwnWindow 'AnyRemoteShellPixelPreview';if($w.foreground){$w} }
        [HoverNative]::Move(30,30)
        $null=Wait-Case 'popup dismissed after activation' {$w=OwnWindow 'AnyRemoteShellVideoFlyout';if(-not$w.visible){$true}}
        Move-ToButton
        $popup=Wait-Case 'popup reopened after activation' {$w=OwnWindow 'AnyRemoteShellVideoFlyout';if($w.visible){$w}}
        [HoverNative]::Move([int](($popup.rect[0]+$popup.rect[2])/2),[int](($popup.rect[1]+$popup.rect[3])/2))

        # A hidden remote tab proxy briefly owns native focus during selection.
        # Read a unique color from the actual client paint, not just the fixture
        # publisher log, before asserting the visible local owner stays active.
        $beforeTransition=@(Events).Count
        [HoverNative]::Down()
        $transition=Wait-Command 'focus_transition_on_press' $beforeTransition
        $null=Wait-Case 'transitional APP frame painted while held' {
            if([HoverNative]::AppPixel($main.hwnd) -eq 0x2080e0){$true}
        }
        $held=OwnWindow 'AnyRemoteShellVideoFlyout'
        $owner=OwnWindow 'AnyRemoteShellPixelPreview'
        if(-not $held.visible -or -not $owner.foreground -or -not [HoverNative]::LeftHeld()){
            throw 'Invisible remote proxy deactivated the local owner during a held preview click'
        }
        Snapshot '03a-transient-inactive-held'
        [HoverNative]::Up()
        $settled=Wait-Command 'focus_transition_on_release' $beforeTransition
        $null=Wait-Case 'settled active APP frame painted' {
            $w=OwnWindow 'AnyRemoteShellPixelPreview'
            if($w.foreground -and [HoverNative]::AppPixel($main.hwnd) -eq 0xb4b4b4){$true}
        }
        if($transition.active -or -not $transition.focus_transition -or -not $settled.active -or $settled.focus_transition -or $settled.focus_revision -ne $transition.focus_revision+1){
            throw 'Simulated proxy transition did not preserve raw focus revision semantics'
        }
        $transitionEvents=@((Events)|Select-Object -Skip $beforeTransition)
        if(@($transitionEvents|Where-Object{$_.WindowFocus -and -not $_.WindowFocus.active}).Count){
            throw 'Transient native focus produced a local blur request'
        }
        Snapshot '03a-transient-focus-settled'
    }
    # Hold inside, leave the whole hover region, then release outside. Both
    # ordered edges must survive even though the popup cannot own global capture.
    $before=@(Events).Count
    [HoverNative]::Down()
    $null=Wait-Case 'held down' { $rows=@(Events)|Select-Object -Skip $before;if(@($rows|Where-Object{$_.Button.down}).Count){$true} }
    [HoverNative]::Move(30,30)
    [HoverNative]::Up()
    $null=Wait-Case 'release outside preserves signed coordinates' { $rows=@(Events)|Select-Object -Skip $before;if(@($rows|Where-Object{$_.Button -and -not $_.Button.down -and $_.Button.x -lt 0 -and $_.Button.y -lt 0}).Count){$true} }
    $null=Wait-Command 'Blur' $before
    Snapshot '03b-release-outside'
    $null=Wait-Case 'popup hidden after leave' {$w=OwnWindow 'AnyRemoteShellVideoFlyout';if(-not $w.visible){$true}}
    Snapshot '04-leave'

    # The application-owned taskbar anchor restores its owner, then a second click
    # toggles minimization. No mouse input is replayed into Explorer.
    $beforeTaskbarClick=OwnWindow 'AnyRemoteShellPixelPreview'
    $expectMinimize=$beforeTaskbarClick.foreground-and-not$beforeTaskbarClick.iconic
    Move-ToButton
    Click
    $null=Wait-Case 'first owner taskbar click' {
        $w=OwnWindow 'AnyRemoteShellPixelPreview';if(($expectMinimize-and$w.iconic)-or(-not$expectMinimize-and-not$w.iconic-and$w.foreground)){$w}
    }
    $first=OwnWindow 'AnyRemoteShellPixelPreview'
    Snapshot '05-owner-click-first'
    Start-Sleep -Milliseconds 180
    Click
    $null=Wait-Case 'second owner click toggles minimize/restore' {
        $w=OwnWindow 'AnyRemoteShellPixelPreview';if($w.iconic -ne $first.iconic){$w}
    }
    Snapshot '06-owner-click-second'
    [HoverNative]::Move(30,30)
    Start-Sleep -Milliseconds 150
    $before=@(Events).Count
    Move-ToButton
    $null=Wait-Command 'Open' $before
    $null=Wait-Case 'popup reopens after native clicks' {$w=OwnWindow 'AnyRemoteShellVideoFlyout';if($w.visible){$w}}
    Snapshot '07-reenter'
    $popup=OwnWindow 'AnyRemoteShellVideoFlyout'
    [HoverNative]::Move([int](($popup.rect[0]+$popup.rect[2])/2),[int](($popup.rect[1]+$popup.rect[3])/2))
    $before=@(Events).Count
    for($i=0;$i-lt 20;$i++){[HoverNative]::Down();[HoverNative]::Up()}
    $null=Wait-Case 'twenty rapid complete clicks' { $rows=@(Events)|Select-Object -Skip $before;if(@($rows|Where-Object{$_.Button -and -not $_.Button.down}).Count -eq 20){$true} }
    $edges=@(@(Events)|Select-Object -Skip $before|Where-Object{$_.Button})
    for($i=0;$i-lt $edges.Count;$i++){if($edges[$i].Button.down -ne ($i%2-eq 0)){throw 'Rapid edges lost order'}}
    Snapshot '08-rapid-clicks'
    [HoverNative]::Move(30,30)
    $null=Wait-Case 'final popup hidden' {$w=OwnWindow 'AnyRemoteShellVideoFlyout';if(-not $w.visible){$true}}
    # A right click opens this application's standard system menu, not JumpList.
    Move-ToButton
    [HoverNative]::RightDown();[HoverNative]::RightUp()
    $menu=Wait-Case 'own system menu' { @([HoverNative]::Windows($process.Id)|Where-Object {$_.kind -eq '#32768' -and $_.visible})|Select-Object -First 1 }
    Snapshot '09-system-menu'
    $null=[HoverNative]::PostMessage([IntPtr]$main.hwnd,0x1f,[IntPtr]::Zero,[IntPtr]::Zero)
    $null=Wait-Case 'system menu dismissed' { if(-not @([HoverNative]::Windows($process.Id)|Where-Object {$_.kind -eq '#32768' -and $_.visible}).Count){$true} }
    [HoverNative]::Move(30,30)
} catch {
    $failure=$_.ToString()
    if($process){Snapshot 'failure'}
} finally {
    try {[HoverNative]::Up()} catch {}
    if($process -and -not $process.HasExited) {
        $process.Refresh()
        if($process.Path -ne $exe -or $process.StartTime.ToUniversalTime().Ticks -ne $startedTicks){throw 'Cleanup identity mismatch'}
        $main=OwnWindow 'AnyRemoteShellPixelPreview'
        if($main){$null=[HoverNative]::PostMessage([IntPtr]$main.hwnd,0x10,[IntPtr]::Zero,[IntPtr]::Zero)}
        if(-not $process.WaitForExit(5000)){$process.Kill();$null=$process.WaitForExit(3000)}
    }
    $closed=($process -and $process.HasExited)
    [HoverNative]::Move($originalPointer.X,$originalPointer.Y)
}
if($errorRead){$errorRead.Result|Set-Content (Join-Path $out 'client-stderr.txt')};$result=@{stderr=if($errorRead){$errorRead.Result}else{''};passed=($null -eq $failure);error=$failure;directory=$out;pid=if($process){$process.Id}else{0};start_ticks=$startedTicks;button=$button;closed=$closed;left_released=(-not [HoverNative]::LeftHeld());cases=$cases;log=$log}
$result | ConvertTo-Json -Depth 20 | Set-Content -LiteralPath (Join-Path $out 'result.json')
$result | ConvertTo-Json -Depth 20 -Compress
