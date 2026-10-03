param(
 [Parameter(Mandatory)][string]$Cli,
 [Parameter(Mandatory)][string]$AgentDll,
 [string]$WindowHelpers='C:\AnyRemoteLab\scripts\thirdparty-window-diagnostics-v2.ps1'
)
$ErrorActionPreference='Stop'
if($env:COMPUTERNAME -ne 'ANYREMOTE-LAB'){throw 'VM only'}
Add-Type @"
using System;using System.Runtime.InteropServices;
public static class TsfFocus {
 [StructLayout(LayoutKind.Sequential)]struct Mouse {public int x,y;public uint data,flags,time;public UIntPtr extra;}
  [StructLayout(LayoutKind.Sequential)]struct Key {public ushort vk,scan;public uint flags,time;public UIntPtr extra;}
 [StructLayout(LayoutKind.Explicit,Size=40)]struct Input {[FieldOffset(0)]public uint type;[FieldOffset(8)]public Mouse mouse;[FieldOffset(8)]public Key key;}
 [DllImport("user32.dll",CharSet=CharSet.Unicode)]static extern IntPtr SendMessageW(IntPtr h,uint m,IntPtr w,System.Text.StringBuilder text);
 public static string ReadText(long hwnd){var s=new System.Text.StringBuilder(8192);SendMessageW(new IntPtr(hwnd),0xD,new IntPtr(s.Capacity),s);return s.ToString();}
 public static void PressKey(ushort vk){var a=new[]{new Input{type=1,key=new Key{vk=vk}},new Input{type=1,key=new Key{vk=vk,flags=2}}};if(SendInput(2,a,40)!=2)throw new Exception("Key rejected");}
 public static void Chord(ushort modifier,ushort key){var a=new[]{new Input{type=1,key=new Key{vk=modifier}},new Input{type=1,key=new Key{vk=key}},new Input{type=1,key=new Key{vk=key,flags=2}},new Input{type=1,key=new Key{vk=modifier,flags=2}}};if(SendInput(4,a,40)!=4)throw new Exception("Chord rejected");}
 public static void Text(string text){var items=new System.Collections.Generic.List<Input>();foreach(char c in text){items.Add(new Input{type=1,key=new Key{scan=c,flags=4}});items.Add(new Input{type=1,key=new Key{scan=c,flags=6}});}var a=items.ToArray();if(SendInput((uint)a.Length,a,40)!=a.Length)throw new Exception("Unicode input failed");}
 [DllImport("user32.dll")]static extern bool SetForegroundWindow(IntPtr h);
 [DllImport("user32.dll")]static extern IntPtr GetForegroundWindow();
 [DllImport("user32.dll")]static extern bool SetCursorPos(int x,int y);
 [DllImport("user32.dll")]static extern uint SendInput(uint n,Input[] a,int size);
 [DllImport("user32.dll")]static extern uint GetWindowThreadProcessId(IntPtr h,out uint p);
 [DllImport("user32.dll")]static extern short GetAsyncKeyState(int k);
 [DllImport("user32.dll")]public static extern IntPtr SendMessageW(IntPtr h,uint m,IntPtr w,IntPtr l);
 [DllImport("user32.dll",CharSet=CharSet.Unicode)]public static extern IntPtr SendMessageW(IntPtr h,uint m,IntPtr w,string l);
 [DllImport("kernel32.dll")]static extern uint GetCurrentThreadId();
 [DllImport("user32.dll")]static extern bool AttachThreadInput(uint a,uint b,bool attach);
 public static void Click(long h,uint pid,int x,int y){uint actual;GetWindowThreadProcessId(new IntPtr(h),out actual);if(actual!=pid)throw new Exception("Identity changed");foreach(var k in new[]{1,2,16,17,18})if(GetAsyncKeyState(k)<0)throw new Exception("Input already held");uint unused;uint currentThread=GetCurrentThreadId(),foregroundThread=GetWindowThreadProcessId(GetForegroundWindow(),out unused);bool attached=currentThread!=foregroundThread&&AttachThreadInput(currentThread,foregroundThread,true);try{SetForegroundWindow(new IntPtr(h));}finally{if(attached)AttachThreadInput(currentThread,foregroundThread,false);}if(GetForegroundWindow().ToInt64()!=h)throw new Exception("Activation denied");if(!SetCursorPos(x,y))throw new Exception("Cursor denied");var a=new[]{new Input{mouse=new Mouse{flags=2}},new Input{mouse=new Mouse{flags=4}}};if(SendInput(2,a,Marshal.SizeOf<Input>())!=2)throw new Exception("Input failed");}
}
"@


. $WindowHelpers
$records=[Collections.Generic.List[object]]::new();$script:imeId=0
function ReadReply {
 $line=$script:p.StandardOutput.ReadLineAsync().WaitAsync([TimeSpan]::FromSeconds(8)).GetAwaiter().GetResult()
 if(-not $line){throw ('Missing IME reply: '+$script:errors.GetAwaiter().GetResult())}
 $line|ConvertFrom-Json
}
function Send($op){$script:p.StandardInput.WriteLine(($op|ConvertTo-Json -Depth 10 -Compress));$script:p.StandardInput.Flush();ReadReply}
function Must($r){if(-not $r.accepted){throw ('IME rejected: '+$r.detail)};$r}
function Snapshot{Must (Send @{kind='snapshot'})}
function Begin {$r=Snapshot;$script:imeId++;$null=Must (Send @{kind='begin';context=$r.context.epoch;composition=$script:imeId})}
function Update([string]$text,[int]$serial=1,[int]$cursor=-1){if($cursor -lt 0){$cursor=$text.Length};Must (Send @{kind='update';composition=$script:imeId;serial=$serial;preedit=@{text=@($text.ToCharArray()|ForEach-Object {[int]$_});cursor=$cursor;attributes=@(0)*$text.Length}})}
function Commit([string]$text,[int]$serial=2){Must (Send @{kind='commit';composition=$script:imeId;serial=$serial;text=@($text.ToCharArray()|ForEach-Object {[int]$_})})}
function Text {[TsfFocus]::ReadText($script:f.edit)}
function Seed([string]$text,[int]$start=0,[int]$end=0){$null=[TsfFocus]::SendMessageW([IntPtr]$script:f.edit,0xC,[IntPtr]0,$text);$null=[TsfFocus]::SendMessageW([IntPtr]$script:f.edit,0xB1,[IntPtr]$start,[IntPtr]$end)}
function Check([bool]$ok,[string]$why){if(-not $ok){throw $why}}
function Case([string]$name,[scriptblock]$test){try{$data=& $test;$records.Add(@{control=$script:f.name;case=$name;passed=$true;data=$data})}catch{$records.Add(@{control=$script:f.name;case=$name;passed=$false;error=$_.ToString();stderr=if($script:p.HasExited){$script:errors.GetAwaiter().GetResult()}else{''}});if(-not $script:p.HasExited){try{$null=Send @{kind='abort';composition=$script:imeId}}catch{}}}}

Add-Type @"
using System;using System.Text;using System.Diagnostics;using System.Runtime.InteropServices;
public static class ImePageReport{
 delegate void EventProc(IntPtr hook,uint ev,IntPtr h,int obj,int child,uint tid,uint time);
 [StructLayout(LayoutKind.Sequential)]struct Point{public int X,Y;}
 [StructLayout(LayoutKind.Sequential)]struct Msg{public IntPtr H;public uint Id;public UIntPtr W;public IntPtr L;public uint Time;public Point Pt;public uint Private;}
 [DllImport("user32.dll",CharSet=CharSet.Unicode)]static extern int GetWindowTextW(IntPtr h,StringBuilder s,int n);
 [DllImport("user32.dll")]static extern uint GetWindowThreadProcessId(IntPtr h,out uint p);
 [DllImport("user32.dll")]static extern IntPtr SetWinEventHook(uint min,uint max,IntPtr module,EventProc callback,uint pid,uint tid,uint flags);
 [DllImport("user32.dll")]static extern bool UnhookWinEvent(IntPtr h);
 [DllImport("user32.dll")]static extern uint MsgWaitForMultipleObjectsEx(uint n,IntPtr handles,uint timeout,uint mask,uint flags);
 [DllImport("user32.dll")]static extern bool PeekMessageW(out Msg m,IntPtr h,uint min,uint max,uint flags);
 [DllImport("user32.dll")]static extern bool TranslateMessage(ref Msg m);
 [DllImport("user32.dll")]static extern IntPtr DispatchMessageW(ref Msg m);
 public static string Changed(long hwnd,uint pid,string old,int timeout){EventProc callback=(h,e,w,o,c,t,ms)=>{};var hook=SetWinEventHook(0x800c,0x800c,IntPtr.Zero,callback,pid,0,0);if(hook==IntPtr.Zero)throw new Exception("Report observer failed");var clock=Stopwatch.StartNew();try{while(true){uint actual;GetWindowThreadProcessId(new IntPtr(hwnd),out actual);if(actual!=pid)throw new Exception("Page window expired");var s=new StringBuilder(32768);GetWindowTextW(new IntPtr(hwnd),s,s.Capacity);var value=s.ToString();if(value.StartsWith("AnyRemoteIME:")&&value!=old)return value;int left=timeout-(int)clock.ElapsedMilliseconds;if(left<=0)throw new TimeoutException("Page report deadline");MsgWaitForMultipleObjectsEx(0,IntPtr.Zero,(uint)left,0x4ff,4);Msg m;while(PeekMessageW(out m,IntPtr.Zero,0,0,1)){TranslateMessage(ref m);DispatchMessageW(ref m);}}}finally{UnhookWinEvent(hook);GC.KeepAlive(callback);}}
}
"@
$main=Get-Content (Join-Path $env:TEMP 'ime-test-edge.json') -Raw|ConvertFrom-Json
$script:f=@{name='edge';pid=$main.Pid;hwnd=$main.Hwnd};$step=0
function ReadDOM([scriptblock]$predicate={param($v) $true}){
 $old='';$deadline=[DateTime]::UtcNow.AddSeconds(8)
 do{
  $left=[int]($deadline-[DateTime]::UtcNow).TotalMilliseconds;if($left -le 0){throw ('DOM condition failed: '+($script:lastDOM|ConvertTo-Json -Depth 10 -Compress))}
  $old=[ImePageReport]::Changed($f.hwnd,$f.pid,$old,$left)
  $encoded=([regex]::Match($old,'^AnyRemoteIME:([A-Za-z0-9+/=]+)')).Groups[1].Value
  $script:lastDOM=[Text.Encoding]::UTF8.GetString([Convert]::FromBase64String($encoded))|ConvertFrom-Json
 }while(-not (& $predicate $script:lastDOM));$script:lastDOM
}
function NextCase{$script:step++;[TsfFocus]::PressKey(0x77);ReadDOM {param($v) $v.step -eq $script:step}}
function ExpectText([string]$text){ReadDOM {param($v) $v.fields.plain.value -ceq $text}}
[TsfFocus]::Click($main.Hwnd,$main.Pid,180,200)
[TsfFocus]::PressKey(0x74);$null=ReadDOM {param($v) $v.step -eq 0}
$info=[Diagnostics.ProcessStartInfo]::new($Cli);$info.UseShellExecute=$false;$info.CreateNoWindow=$true;$info.RedirectStandardOutput=$true;$info.RedirectStandardError=$true;$info.RedirectStandardInput=$true
foreach($a in @('run','--pid',$f.pid,'--hwnd',$f.hwnd,'--dll',$AgentDll)){$info.ArgumentList.Add([string]$a)}
$script:p=[Diagnostics.Process]::Start($info);$script:errors=$p.StandardError.ReadToEndAsync()
try {
 $initial=ReadReply;Check $initial.accepted 'Attach failed'
 1..10|ForEach-Object {$null=NextCase}
 Case 'selected-rich-range-safe-fallback' {$before=NextCase;$ctx=Snapshot;Check (-not $ctx.context.supported) 'Selection advertised native';$imeId++;$r=Send @{kind='begin';context=$ctx.context.epoch;composition=$imeId};Check (-not $r.accepted) 'Selection begin accepted';$after=ReadDOM;Check ($before.fields.rich.html -ceq $after.fields.rich.html) 'Selection refusal changed format';[TsfFocus]::Text('替换');$committed=ReadDOM {param($v) $v.fields.rich.value -ceq 'Bo替换lic'};@{preserved=$after.fields.rich;committed=$committed.fields.rich}}
 Case 'small-font-caret-position' {$before=NextCase;Begin;$null=Update 'small';$v=ReadDOM {param($v) $v.fields.small.value -ceq 'small small'};$a=Snapshot;$null=Update 'small' 2 0;$null=ReadDOM {param($v) $v.fields.small.start -eq 6};$b=Snapshot;$null=Commit '小😀' 3;$after=ReadDOM {param($v) $v.fields.small.value -ceq 'small 小😀'};Check ($before.fields.small.font -ceq $after.fields.small.font) 'Font changed';Check ($a.context.caret[0] -gt $b.context.caret[0]) 'Cursor position ignored';@{before=$before.fields.small;after=$after.fields.small;end=$a.context.caret;start=$b.context.caret}}
 Case 'native-undo-redo' {$null=NextCase;Begin;$null=Update 'one';$null=Update 'two' 2;$null=Commit '最终' 3;$committed=ExpectText '最终original';[TsfFocus]::Chord(17,90);$undo=ExpectText 'original';[TsfFocus]::Chord(17,89);$redo=ExpectText '最终original';@{undo=$undo.fields.plain;redo=$redo.fields.plain}}
 Case 'rtl-caret-and-text' {$null=NextCase;Begin;$a=Update 'عربي';$during=ReadDOM {param($v) $v.fields.rtl.value -like '*عربي*'};$b=Update 'عربي' 2 0;$null=Commit 'عربي' 3;$after=ReadDOM {param($v) @($v.events|Where-Object type -eq 'compositionend').Count -eq 1};@{text=$after.fields.rtl.value;start=$b.context.caret;end=$a.context.caret}}
 Case 'rich-font-inheritance' {$null=NextCase;Begin;$null=Update '测试';$during=ReadDOM {param($v) $v.fields.rich.value -like '*测试*'};$null=Commit '测试';$after=ReadDOM {param($v) @($v.events|Where-Object type -eq 'compositionend').Count -eq 1};Check ($after.fields.rich.html -like '*<i>*测试*</i>*') 'Italic style lost';$after.fields.rich}
 Case 'bounded-surrogate-document-feed' {$null=NextCase;$r=Snapshot;Check ($r.context.surrounding.text.Count -le 4096) 'Context unbounded';$r.context.surrounding}
 Case 'owner-process-crash-cleanup' {$null=NextCase;Begin;$null=Update 'unfinished';$null=ExpectText 'unfinished';$p.Kill();$p.WaitForExit();$after=ExpectText '';Check (@($after.events|Where-Object type -eq 'compositionend').Count -eq 1) 'Owner exit did not terminate';$after}
}finally{if(-not $p.HasExited){$p.StandardInput.Close();if(-not $p.WaitForExit(8000)){$p.Kill()}}}
$records.ToArray()
