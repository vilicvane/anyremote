#Requires -Version 7.0
# VM-only local UI acceptance. It simulates source state; no real remote APP is controlled.
param(
    [string]$Directory = 'C:\AnyRemoteLab\window-focus-20261011',
    [string]$Bitmap = 'C:\AnyRemoteLab\window-focus-20261011\app.bmp'
)
$ErrorActionPreference = 'Stop'
if ($env:COMPUTERNAME -cne 'ANYREMOTE-LAB') { throw 'Dedicated VM only' }
if ((Get-Process -Id $PID).SessionId -ne 1) { throw 'Run in ordinary interactive session 1' }
$identity = [Security.Principal.WindowsIdentity]::GetCurrent()
if (([Security.Principal.WindowsPrincipal]::new($identity)).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) { throw 'Run without elevation' }

Add-Type @'
using System;
using System.IO;
using System.Text;
using System.Threading;
using System.Runtime.InteropServices;
public sealed class WindowFocusHarness : IDisposable {
 public readonly AutoResetEvent Changed = new AutoResetEvent(false);
 public readonly ManualResetEvent Ready = new ManualResetEvent(false);
 public IntPtr Neutral;
 public string Error;
 readonly Thread thread;
 readonly FileSystemWatcher watcher;
 readonly WinEvent hookProc;
 readonly WndProc windowProc;
 readonly string className = "AnyRemoteFocusHarness_" + Guid.NewGuid().ToString("N");
 IntPtr hook;
 int grantOnActivation,grantAttempts,grantResult,lastGrantedPid;
 public int GrantAttempts {get{return Volatile.Read(ref grantAttempts);}}
 public bool GrantSucceeded {get{return Volatile.Read(ref grantResult)==1;}}
 public int LastGrantedPid {get{return Volatile.Read(ref lastGrantedPid);}}
 public void ArmForegroundGrant(int pid) {
  if(pid<=0)throw new ArgumentOutOfRangeException("pid");
  Volatile.Write(ref grantResult,0);Volatile.Write(ref grantOnActivation,pid);
 }
 delegate IntPtr WndProc(IntPtr h,uint m,IntPtr w,IntPtr l);
 delegate bool EnumProc(IntPtr h,IntPtr p);
 delegate void WinEvent(IntPtr hook,uint ev,IntPtr h,int obj,int child,uint t,uint time);
 [StructLayout(LayoutKind.Sequential, CharSet=CharSet.Unicode)] struct WndClass {
  public uint style; public WndProc proc; public int clsExtra,wndExtra; public IntPtr instance,icon,cursor,background;
  public string menu, name;
 }
 [StructLayout(LayoutKind.Sequential)] struct Msg { public IntPtr h; public uint m; public UIntPtr w; public IntPtr l; public uint time; public int x,y; public uint priv; }
 [StructLayout(LayoutKind.Sequential)] public struct Point { public int X,Y; }
 [StructLayout(LayoutKind.Sequential)] public struct Rect { public int Left,Top,Right,Bottom; }
 [StructLayout(LayoutKind.Sequential)] struct MonitorInfo { public uint Size;public Rect Monitor,Work;public uint Flags; }
 public sealed class ActivationDiagnostic {
  public string Phase,HitClass; public long Target,Foreground,Hit,HitRoot;
  public uint TargetPid,HitPid,Dpi; public Rect Bounds,Screen; public Point Point;
  public long HitTest; public bool NativeAccepted,InputInjected;
 }
 static readonly System.Collections.Generic.List<ActivationDiagnostic> diagnostics=new System.Collections.Generic.List<ActivationDiagnostic>();
 public static ActivationDiagnostic[] ActivationDiagnostics(){lock(diagnostics)return diagnostics.ToArray();}
 [StructLayout(LayoutKind.Sequential)] struct Mouse { public int x,y; public uint data,flags,time; public UIntPtr extra; }
 [StructLayout(LayoutKind.Explicit)] struct Union { [FieldOffset(0)] public Mouse mouse; }
 [StructLayout(LayoutKind.Sequential)] struct Input { public uint type; public Union data; }
 [DllImport("kernel32.dll",CharSet=CharSet.Unicode)] static extern IntPtr GetModuleHandle(string name);
 [DllImport("user32.dll",CharSet=CharSet.Unicode)] static extern ushort RegisterClass(ref WndClass c);
 [DllImport("user32.dll",CharSet=CharSet.Unicode)] static extern bool UnregisterClass(string n,IntPtr i);
 [DllImport("user32.dll",CharSet=CharSet.Unicode)] static extern IntPtr CreateWindowEx(uint ex,string c,string n,uint s,int x,int y,int w,int h,IntPtr parent,IntPtr menu,IntPtr i,IntPtr p);
 [DllImport("user32.dll")] static extern IntPtr DefWindowProc(IntPtr h,uint m,IntPtr w,IntPtr l);
 [DllImport("user32.dll")] static extern bool DestroyWindow(IntPtr h);
 [DllImport("user32.dll")] static extern void PostQuitMessage(int code);
 [DllImport("user32.dll")] static extern int GetMessage(out Msg m,IntPtr h,uint min,uint max);
 [DllImport("user32.dll")] static extern bool TranslateMessage(ref Msg m);
 [DllImport("user32.dll")] static extern IntPtr DispatchMessage(ref Msg m);
 [DllImport("user32.dll")] public static extern bool PostMessage(IntPtr h,uint m,IntPtr w,IntPtr l);
 [DllImport("user32.dll")] static extern bool ShowWindow(IntPtr h,int command);
 [DllImport("user32.dll")] static extern bool SetForegroundWindow(IntPtr h);
 [DllImport("user32.dll")] static extern bool SetWindowPos(IntPtr h,IntPtr after,int x,int y,int w,int height,uint flags);
 [DllImport("user32.dll")] static extern IntPtr MonitorFromWindow(IntPtr h,uint flags);
 [DllImport("user32.dll",CharSet=CharSet.Unicode)] static extern bool GetMonitorInfo(IntPtr monitor,ref MonitorInfo info);
 [DllImport("user32.dll")] static extern IntPtr SetThreadDpiAwarenessContext(IntPtr context);
 [DllImport("user32.dll")] static extern int GetSystemMetricsForDpi(int metric,uint dpi);
 [DllImport("user32.dll")] static extern IntPtr SendMessageTimeout(IntPtr h,uint message,IntPtr w,IntPtr l,uint flags,uint timeout,out UIntPtr result);
 [DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow();
 [DllImport("user32.dll")] public static extern bool AllowSetForegroundWindow(uint pid);
 [DllImport("user32.dll")] static extern IntPtr SetWinEventHook(uint min,uint max,IntPtr mod,WinEvent proc,uint pid,uint tid,uint flags);
 [DllImport("user32.dll")] static extern bool UnhookWinEvent(IntPtr hook);
 [DllImport("user32.dll")] static extern bool EnumWindows(EnumProc proc,IntPtr p);
 [DllImport("user32.dll")] public static extern uint GetWindowThreadProcessId(IntPtr h,out uint pid);
 [DllImport("user32.dll",CharSet=CharSet.Unicode)] static extern int GetClassName(IntPtr h,StringBuilder s,int n);
 [DllImport("user32.dll")] static extern bool GetWindowRect(IntPtr h,out Rect r);
 [DllImport("user32.dll")] static extern IntPtr WindowFromPoint(Point p);
 [DllImport("user32.dll")] static extern IntPtr GetAncestor(IntPtr h,uint f);
 [DllImport("user32.dll")] static extern int GetSystemMetrics(int n);
 [DllImport("user32.dll")] static extern uint SendInput(uint count,Input[] inputs,int size);
 [DllImport("user32.dll")] public static extern bool GetCursorPos(out Point p);
 [DllImport("user32.dll")] public static extern bool SetCursorPos(int x,int y);
 [DllImport("user32.dll")] public static extern uint GetDpiForWindow(IntPtr h);
 public WindowFocusHarness(string directory) {
  windowProc = (h,m,w,l) => {
   if(m==0x10){DestroyWindow(h);return IntPtr.Zero;}
   if(m==2){PostQuitMessage(0);return IntPtr.Zero;}
   if(m==6&&(w.ToInt64()&0xffff)!=0){
    // Grant from the newly active, test-owned foreground process before the
    // simulated source responds to the client's local loss. This keeps the
    // merged-snapshot case independent of Windows foreground denial.
    int pid=Interlocked.Exchange(ref grantOnActivation,0);
    if(pid>0){
     bool allowed=AllowSetForegroundWindow((uint)pid);
     Volatile.Write(ref lastGrantedPid,pid);Volatile.Write(ref grantResult,allowed?1:-1);
     Interlocked.Increment(ref grantAttempts);Changed.Set();
    }
   }
   return DefWindowProc(h,m,w,l);
  };
  hookProc = (k,e,h,o,c,t,time) => Changed.Set();
  watcher = new FileSystemWatcher(directory,"commands.jsonl");
  watcher.Changed += (s,e)=>Changed.Set(); watcher.Created += (s,e)=>Changed.Set(); watcher.EnableRaisingEvents=true;
  thread = new Thread(Loop); thread.IsBackground=true; thread.SetApartmentState(ApartmentState.STA); thread.Start();
 }
 void Loop() {
  IntPtr instance=GetModuleHandle(null);
  try {
   var c=new WndClass{proc=windowProc,instance=instance,name=className,background=new IntPtr(6)};
   if(RegisterClass(ref c)==0)throw new Exception("RegisterClass failed");
   Neutral=CreateWindowEx(0x80,className,"AnyRemote focus neutral (test owned)",0x00CF0000,60,60,520,180,IntPtr.Zero,IntPtr.Zero,instance,IntPtr.Zero);
   if(Neutral==IntPtr.Zero)throw new Exception("neutral window creation failed");
   hook=SetWinEventHook(3,3,IntPtr.Zero,hookProc,0,0,0);
   if(hook==IntPtr.Zero)throw new Exception("foreground hook failed");
   ShowWindow(Neutral,5); Ready.Set();
   Msg m;int result;while((result=GetMessage(out m,IntPtr.Zero,0,0))>0){TranslateMessage(ref m);DispatchMessage(ref m);}if(result<0)throw new Exception("neutral message loop failed");
  } catch(Exception e){Error=e.ToString();Ready.Set();}
  finally {if(hook!=IntPtr.Zero)UnhookWinEvent(hook);UnregisterClass(className,instance);Changed.Set();}
 }
 public static IntPtr Client(int pid) {
  IntPtr found=IntPtr.Zero;
  EnumWindows((h,p)=>{uint owner;GetWindowThreadProcessId(h,out owner);if(owner==(uint)pid){var c=new StringBuilder(256);GetClassName(h,c,c.Capacity);if(c.ToString()=="AnyRemoteShellPixelPreview"){found=h;return false;}}return true;},IntPtr.Zero);
  return found;
 }
 static void VerifyOwn(IntPtr hwnd,int pid){uint owner;GetWindowThreadProcessId(hwnd,out owner);if(owner!=(uint)pid)throw new Exception("activation target identity mismatch");}
 public void LayoutOwn(IntPtr client,int pid) {
  VerifyOwn(Neutral,Environment.ProcessId);VerifyOwn(client,pid);
  IntPtr old=SetThreadDpiAwarenessContext(new IntPtr(-4));
  try {
   var info=new MonitorInfo{Size=(uint)Marshal.SizeOf(typeof(MonitorInfo))};
   if(!GetMonitorInfo(MonitorFromWindow(client,2),ref info))throw new Exception("test monitor bounds unavailable");
   Rect r;if(!GetWindowRect(client,out r))throw new Exception("client bounds unavailable");
   uint dpi=GetDpiForWindow(client);int gap=Math.Max(8,(int)(12*dpi/96));
   int width=info.Work.Right-info.Work.Left-2*gap,height=info.Work.Bottom-info.Work.Top;
   int neutralHeight=Math.Min(Math.Max(64,(int)(84*dpi/96)),height/3);
   int clientTop=info.Work.Top+neutralHeight+2*gap,clientHeight=info.Work.Bottom-gap-clientTop;
   if(width<240||clientHeight<120)throw new Exception("test desktop too small for two visible title bars");
   // Both title bars stay reachable even when foreground permission is denied.
   // Reposition only the two PID-checked test windows, without activation/Z-order.
   if(!SetWindowPos(Neutral,IntPtr.Zero,info.Work.Left+gap,info.Work.Top+gap,Math.Min(520,width),neutralHeight,0x14))throw new Exception("neutral layout failed");
   if(!SetWindowPos(client,IntPtr.Zero,info.Work.Left+gap,clientTop,Math.Min(r.Right-r.Left,width),Math.Min(r.Bottom-r.Top,clientHeight),0x14))throw new Exception("client layout failed");
  }finally{SetThreadDpiAwarenessContext(old);}
 }
 static ActivationDiagnostic RecordActivation(string phase,IntPtr hwnd,Point p,bool accepted) {
  Rect r;GetWindowRect(hwnd,out r);uint pid;GetWindowThreadProcessId(hwnd,out pid);
  int left=GetSystemMetrics(76),top=GetSystemMetrics(77);
  IntPtr hit=WindowFromPoint(p);uint hitPid;GetWindowThreadProcessId(hit,out hitPid);
  var name=new StringBuilder(256);GetClassName(hit,name,name.Capacity);
  var row=new ActivationDiagnostic{Phase=phase,Target=hwnd.ToInt64(),TargetPid=pid,Foreground=GetForegroundWindow().ToInt64(),Bounds=r,
   Screen=new Rect{Left=left,Top=top,Right=left+GetSystemMetrics(78),Bottom=top+GetSystemMetrics(79)},Point=p,Dpi=GetDpiForWindow(hwnd),
   Hit=hit.ToInt64(),HitRoot=GetAncestor(hit,2).ToInt64(),HitPid=hitPid,HitClass=name.ToString(),NativeAccepted=accepted};
  lock(diagnostics)diagnostics.Add(row);return row;
 }
 public static void ActivateOwn(IntPtr hwnd,int pid) {
  VerifyOwn(hwnd,pid);IntPtr old=SetThreadDpiAwarenessContext(new IntPtr(-4));
  try {
   ShowWindow(hwnd,9);bool accepted=SetForegroundWindow(hwnd);
   RecordActivation("native",hwnd,new Point(),accepted);
   if(accepted||GetForegroundWindow()==hwnd)return;
   // Only inject into a current, on-screen HTCAPTION belonging to this target.
   // In particular, an overlapping fixture window is not a valid substitute.
   Rect r;if(!GetWindowRect(hwnd,out r))throw new Exception("target bounds unavailable");
   uint dpi=GetDpiForWindow(hwnd);int caption=GetSystemMetricsForDpi(4,dpi);
   int border=GetSystemMetricsForDpi(33,dpi)+GetSystemMetricsForDpi(92,dpi);
   int y=r.Top+border+Math.Max(1,caption/2),margin=Math.Max(48,(int)(96*dpi/96));
   foreach(int x in new int[]{r.Left+margin,(r.Left+r.Right)/2,r.Right-margin}) {
    var p=new Point{X=x,Y=y};var row=RecordActivation("candidate",hwnd,p,false);
    if(p.X<row.Screen.Left||p.X>=row.Screen.Right||p.Y<row.Screen.Top||p.Y>=row.Screen.Bottom||row.HitRoot!=hwnd.ToInt64())continue;
    UIntPtr hitTest;long packed=(ushort)p.X|((long)(ushort)p.Y<<16);
    if(SendMessageTimeout(hwnd,0x84,IntPtr.Zero,new IntPtr(packed),3,200,out hitTest)==IntPtr.Zero)continue;
    row.HitTest=(long)hitTest.ToUInt64();if(row.HitTest!=2)continue;
    int width=row.Screen.Right-row.Screen.Left,height=row.Screen.Bottom-row.Screen.Top;
    if(width<=1||height<=1)throw new Exception("invalid virtual screen bounds; no pointer injected");
    if(GetForegroundWindow()==hwnd)return;
    if(GetAncestor(WindowFromPoint(p),2)!=hwnd)throw new Exception("test target became obscured; no pointer injected");
    var inputs=new Input[]{
     new Input{type=0,data=new Union{mouse=new Mouse{x=(int)Math.Round((p.X-row.Screen.Left)*65535.0/(width-1)),y=(int)Math.Round((p.Y-row.Screen.Top)*65535.0/(height-1)),flags=0xC001}}},
     new Input{type=0,data=new Union{mouse=new Mouse{flags=2}}},new Input{type=0,data=new Union{mouse=new Mouse{flags=4}}}};
    if(SendInput(3,inputs,Marshal.SizeOf(typeof(Input)))!=3)throw new Exception("test click injection failed");
    row.InputInjected=true;return;
   }
   throw new Exception("no visible test-owned caption point; no pointer injected; see activation diagnostics");
  }finally{SetThreadDpiAwarenessContext(old);}
 }
 public void Dispose(){if(Neutral!=IntPtr.Zero)PostMessage(Neutral,0x10,IntPtr.Zero,IntPtr.Zero);thread.Join(5000);watcher.Dispose();Ready.Dispose();Changed.Dispose();}
}
'@

$id = [guid]::NewGuid().ToString('N')
$prefix = 'Local\AnyRemote.WindowFocus.' + $id
$out = Join-Path $Directory ('acceptance-' + $id)
$null = New-Item -ItemType Directory -Path $out
$log = Join-Path $out 'commands.jsonl'
$exe = (Resolve-Path (Join-Path $Directory 'window_ui_fixture.exe')).Path
$bitmapPath = (Resolve-Path $Bitmap).Path
$process = $null
$harness = $null
$client = [IntPtr]::Zero
$startedTicks = 0L
$failure = $null
$cases = [Collections.Generic.List[object]]::new()
$namedEvents = @{}
$pointer = [WindowFocusHarness+Point]::new()
$null = [WindowFocusHarness]::GetCursorPos([ref]$pointer)

function Read-Events {
    if (-not (Test-Path -LiteralPath $log)) { return @() }
    $stream = [IO.File]::Open($log,[IO.FileMode]::Open,[IO.FileAccess]::Read,[IO.FileShare]::ReadWrite)
    try {
        $reader = [IO.StreamReader]::new($stream)
        @($reader.ReadToEnd().Split("`n") | Where-Object { $_.Trim() } | ForEach-Object { try { $_ | ConvertFrom-Json -ErrorAction Stop } catch {} })
    } finally { $stream.Dispose() }
}
function Wait-Case([string]$Name,[scriptblock]$Predicate) {
    $clock = [Diagnostics.Stopwatch]::StartNew()
    while ($true) {
        $value = & $Predicate
        if ($value) { return $value }
        if ($process -and $process.HasExited) { throw "Fixture exited during $Name" }
        if ($harness.Error) { throw $harness.Error }
        $remaining = 10000 - [int]$clock.ElapsedMilliseconds
        if ($remaining -le 0) { throw "Diagnostic deadline: $Name" }
        $null = $harness.Changed.WaitOne($remaining)
    }
}
function Mark([string]$Name) {
    $row = @{ case=$Name;foreground=[WindowFocusHarness]::GetForegroundWindow().ToInt64();client=$client.ToInt64();neutral=$harness.Neutral.ToInt64();grant_attempts=$harness.GrantAttempts;grant_succeeded=$harness.GrantSucceeded;granted_pid=$harness.LastGrantedPid;activation_diagnostics=[WindowFocusHarness]::ActivationDiagnostics();events=@(Read-Events) }
    $row | ConvertTo-Json -Depth 15 | Set-Content -LiteralPath (Join-Path $out ($Name+'.json'))
    $cases.Add($row)
}
function Focus-Commands([int]$From) {
    @(@(Read-Events) | Select-Object -Skip $From | Where-Object { $_.kind -eq 'command' -and $_.command.WindowFocus })
}
function Check-Quiet([string]$Name,[int]$From,[int]$Expected) {
    # An explicit 500ms acceptance observation checks for asynchronous echo.
    # The fixture/client itself has no focus polling or settling timer.
    $clock = [Diagnostics.Stopwatch]::StartNew()
    do {
        if (@(Focus-Commands $From).Count -gt $Expected) { throw "$Name produced repeated focus commands" }
        $remaining = 500 - [int]$clock.ElapsedMilliseconds
        if ($remaining -gt 0) { $null = $harness.Changed.WaitOne($remaining) }
    } while ($remaining -gt 0)
    if (@(Focus-Commands $From).Count -ne $Expected) { throw "$Name focus command count differs" }
}
function Barrier {
    $from = @(Read-Events).Count
    $null = $namedEvents.barrier.Set()
    $null = Wait-Case 'fixture barrier' { @(@(Read-Events) | Select-Object -Skip $from | Where-Object kind -eq 'barrier') | Select-Object -Last 1 }
}
function Wait-Focus([bool]$Active,[int]$From) {
    Wait-Case "local focus $Active" {
        $rows = @(Read-Events) | Select-Object -Skip $From
        $intent = @($rows | Where-Object { $_.kind -eq 'command' -and $_.command.WindowFocus -and $_.command.WindowFocus.active -eq $Active }) | Select-Object -Last 1
        if ($intent) {
            $ack = @($rows | Where-Object { $_.kind -eq 'state' -and $_.info.focus_ack -ge $intent.command.WindowFocus.request -and $_.info.active -eq $Active }) | Select-Object -Last 1
            if ($ack) { return $ack }
        }
    }
}

try {
    $harness = [WindowFocusHarness]::new($out)
    if (-not $harness.Ready.WaitOne(10000) -or $harness.Error) { throw "Neutral window failed: $($harness.Error)" }
    $start = [Diagnostics.ProcessStartInfo]::new($exe)
    $start.UseShellExecute = $false
    $start.CreateNoWindow = $true
    foreach ($argument in @($bitmapPath,$log,$prefix)) { $start.ArgumentList.Add($argument) }
    $process = [Diagnostics.Process]::Start($start)
    $startedTicks = $process.StartTime.ToUniversalTime().Ticks
    $null = Wait-Case 'fixture ready' { @(Read-Events) | Where-Object kind -eq 'ready' | Select-Object -Last 1 }
    foreach ($name in @('active','inactive','barrier','merge-next-blur')) { $namedEvents[$name] = [Threading.EventWaitHandle]::OpenExisting($prefix+'.'+$name) }
    $client = Wait-Case 'client HWND' { $h=[WindowFocusHarness]::Client($process.Id);if($h-ne[IntPtr]::Zero){$h} }
    $null = Wait-Case 'client DPI configure' {
        @(Read-Events) | Where-Object { $_.kind -eq 'command' -and $_.command.Configure -and $_.command.Configure.dpi -eq [WindowFocusHarness]::GetDpiForWindow($client) } | Select-Object -Last 1
    }
    # Establish both sides before measuring transitions. Waiting only for the
    # foreground HWND can race the client's posted focus-check message.
    [WindowFocusHarness]::ActivateOwn($client,$process.Id)
    $null = Wait-Case 'initial client focus acknowledged' {
        $state = @(Read-Events) | Where-Object kind -eq 'state' | Select-Object -Last 1
        if ($state.info.active -and $state.info.focus_ack -gt 0 -and [WindowFocusHarness]::GetForegroundWindow() -eq $client) { $state }
    }
    $harness.LayoutOwn($client,$process.Id)
    $from = @(Read-Events).Count
    [WindowFocusHarness]::ActivateOwn($harness.Neutral,$PID)
    $null = Wait-Case 'neutral baseline foreground' { [WindowFocusHarness]::GetForegroundWindow() -eq $harness.Neutral }
    $null = Wait-Focus $false $from
    Barrier
    Check-Quiet 'baseline' @(Read-Events).Count 0
    Mark '00-baseline'

    $from = @(Read-Events).Count
    [WindowFocusHarness]::ActivateOwn($client,$process.Id)
    $null = Wait-Case 'client foreground after local gain' { [WindowFocusHarness]::GetForegroundWindow() -eq $client }
    $null = Wait-Focus $true $from
    Check-Quiet 'local gain' $from 1
    Mark '01-local-gain'

    $from = @(Read-Events).Count
    [WindowFocusHarness]::ActivateOwn($harness.Neutral,$PID)
    $null = Wait-Case 'neutral foreground after local loss' { [WindowFocusHarness]::GetForegroundWindow() -eq $harness.Neutral }
    $null = Wait-Focus $false $from
    Check-Quiet 'local loss' $from 1
    Mark '02-local-loss'

    # The foreground process owns the neutral window and explicitly grants this
    # fixture activation permission. Success does not imply bypassing Windows policy.
    if (-not [WindowFocusHarness]::AllowSetForegroundWindow([uint32]$process.Id)) { throw 'OS denied foreground permission grant for remote-gain case' }
    $from = @(Read-Events).Count
    $null = $namedEvents.active.Set()
    $null = Wait-Case 'remote gain published' { @(@(Read-Events) | Select-Object -Skip $from | Where-Object { $_.kind -eq 'state' -and $_.cause -eq 'remote' -and $_.info.active }) | Select-Object -Last 1 }
    $null = Wait-Case 'remote gain maps to client foreground' { [WindowFocusHarness]::GetForegroundWindow() -eq $client }
    Barrier
    Check-Quiet 'remote gain' $from 0
    Mark '03-remote-gain'

    $from = @(Read-Events).Count
    $null = $namedEvents.inactive.Set()
    $null = Wait-Case 'remote loss published' { @(@(Read-Events) | Select-Object -Skip $from | Where-Object { $_.kind -eq 'state' -and $_.cause -eq 'remote' -and -not $_.info.active }) | Select-Object -Last 1 }
    $null = Wait-Case 'remote loss returns to neutral' { [WindowFocusHarness]::GetForegroundWindow() -eq $harness.Neutral }
    Barrier
    Check-Quiet 'remote loss' $from 0
    Mark '04-remote-loss'

    # Establish an active baseline, then produce one latest-value update that
    # contains both our blur acknowledgement and a later native activation.
    $from = @(Read-Events).Count
    [WindowFocusHarness]::ActivateOwn($client,$process.Id)
    $baseline = Wait-Focus $true $from
    $null = Wait-Case 'merged case active baseline' { [WindowFocusHarness]::GetForegroundWindow() -eq $client }
    Check-Quiet 'merged baseline' $from 1
    $from = @(Read-Events).Count
    $null = $namedEvents['merge-next-blur'].Set()
    $null = Wait-Case 'merged focus armed' { @(@(Read-Events) | Select-Object -Skip $from | Where-Object kind -eq 'merge_armed') | Select-Object -Last 1 }
    $grantBefore = $harness.GrantAttempts
    $harness.ArmForegroundGrant($process.Id)
    $from = @(Read-Events).Count
    [WindowFocusHarness]::ActivateOwn($harness.Neutral,$PID)
    # The client may already be active again; observing the transient neutral
    # HWND here would incorrectly fail a successful, immediate reactivation.
    $null = Wait-Case 'merged focus foreground permission' { $harness.GrantAttempts -gt $grantBefore }
    if (-not $harness.GrantSucceeded -or $harness.LastGrantedPid -ne $process.Id) { throw 'OS denied foreground permission grant for merged-focus case' }
    $merged = Wait-Case 'merged focus published' { @(@(Read-Events) | Select-Object -Skip $from | Where-Object { $_.kind -eq 'state' -and $_.cause -eq 'merged-focus' }) | Select-Object -Last 1 }
    $intents = @(Focus-Commands $from)
    if ($intents.Count -ne 1 -or $intents[0].command.WindowFocus.active) { throw 'Merged-focus case must start with exactly one local blur intent' }
    $request = $intents[0].command.WindowFocus.request
    if ($merged.info.focus_ack -ne $request -or -not $merged.info.active -or $merged.info.focus_ack_revision -ne ($baseline.info.focus_revision + 1) -or $merged.info.focus_revision -ne ($merged.info.focus_ack_revision + 1)) { throw 'Merged-focus acknowledgement and native revision were not distinct' }
    $null = Wait-Case 'merged remote activation maps to client foreground' { [WindowFocusHarness]::GetForegroundWindow() -eq $client }
    Barrier
    Check-Quiet 'merged focus' $from 1
    $settled = @(@(Read-Events) | Select-Object -Skip $from | Where-Object { $_.kind -eq 'state' -and $_.info.focus_ack -eq $request })
    if ($settled.Count -ne 1 -or $settled[0].cause -ne 'merged-focus') { throw 'Merged-focus fixture published an intermediate acknowledgement or an echo' }
    Mark '05-merged-focus'
} catch {
    $failure = $_.ToString()
    if ($harness) { Mark 'failure' }
} finally {
    if ($process -and -not $process.HasExited) {
        $process.Refresh()
        if ($process.Path -ine $exe -or $process.StartTime.ToUniversalTime().Ticks -ne $startedTicks) { throw 'Fixture cleanup identity mismatch' }
        if ($client -ne [IntPtr]::Zero) { $null = [WindowFocusHarness]::PostMessage($client,0x10,[IntPtr]::Zero,[IntPtr]::Zero) }
        if (-not $process.WaitForExit(5000)) { $process.Kill();$null=$process.WaitForExit(3000) }
    }
    foreach ($event in $namedEvents.Values) { $event.Dispose() }
    if ($harness) { $harness.Dispose() }
    $null = [WindowFocusHarness]::SetCursorPos($pointer.X,$pointer.Y)
}
$result = @{ passed=($null-eq$failure);error=$failure;simulated_source=$true;directory=$out;pid=if($process){$process.Id}else{0};closed=($process-and$process.HasExited);cases=$cases }
[WindowFocusHarness]::ActivationDiagnostics() | ConvertTo-Json -Depth 10 | Set-Content -LiteralPath (Join-Path $out 'activation-diagnostics.json')
$result | ConvertTo-Json -Depth 20 | Set-Content -LiteralPath (Join-Path $out 'result.json')
$result | ConvertTo-Json -Depth 20 -Compress
