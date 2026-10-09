param(
 [Parameter(Mandatory)][string]$Cli,
 [Parameter(Mandatory)][string]$AgentDll,
 [string]$WindowHelpers='C:\AnyRemoteLab\scripts\thirdparty-window-diagnostics-v2.ps1',
 [string]$FixtureRecord=(Join-Path $env:TEMP 'ime-fixtures.json')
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
foreach($script:f in (Get-Content -LiteralPath $FixtureRecord -Raw|ConvertFrom-Json)){
 $e=[LabWindows]::Read($f.edit);[TsfFocus]::Click($f.hwnd,$f.pid,($e.Bounds.Left+30),($e.Bounds.Top+20))
 $info=[Diagnostics.ProcessStartInfo]::new($Cli);$info.UseShellExecute=$false;$info.CreateNoWindow=$true;$info.RedirectStandardOutput=$true;$info.RedirectStandardError=$true;$info.RedirectStandardInput=$true
 foreach($a in @('run','--pid',$f.pid,'--hwnd',$f.hwnd,'--dll',$AgentDll)){$info.ArgumentList.Add([string]$a)}
 $script:p=[Diagnostics.Process]::Start($info);$script:errors=$p.StandardError.ReadToEndAsync()
 try{
  $initial=ReadReply;Check $initial.accepted 'Attach/snapshot failed'
  if($f.name -eq 'edit'){
   Case 'legacy-capability-refused' {$r=Snapshot;Check (-not $r.context.supported) 'Legacy EDIT claimed native composition';$r.context}
   Case 'legacy-begin-cannot-modify-selection' {Seed 'preserve me' 0 11;$script:imeId++;$r=Send @{kind='begin';context=$initial.context.epoch;composition=$script:imeId};Check (-not $r.accepted) 'Legacy begin accepted';Check ((Text) -ceq 'preserve me') 'Legacy selection changed';Text}
   continue
  }
  Case 'preedit-update-commit-unicode' {Seed '';Begin;$first=Update 'shuru';$second=Update '输入😀é' 2 2;$final=Commit '输入😀é' 3;Check ((Text) -ceq '输入😀é') ('Final text: '+(Text));@{first=$first;second=$second;final=$final;text=(Text)}}
  Case 'selected-text-safe-fallback' {Seed 'ABC输入😀XYZ' 3 7;$r=Snapshot;Check (-not $r.context.supported) 'Selection should preserve formatting via local fallback';$script:imeId++;$b=Send @{kind='begin';context=$r.context.epoch;composition=$script:imeId};Check (-not $b.accepted) 'Selected begin accepted';Check ((Text) -ceq 'ABC输入😀XYZ') 'Selection modified';Text}
  Case 'cancel-preserves-surrounding' {Seed 'ABC输入😀XYZ' 3 3;Begin;$null=Update '临时';$null=Must (Send @{kind='cancel';composition=$script:imeId;serial=2});Check ((Text) -ceq 'ABC输入😀XYZ') 'Cancel changed surrounding';Text}
  Case 'ordered-and-duplicate-rejection' {Seed '';Begin;$null=Update 'one';$duplicate=Send @{kind='update';composition=$script:imeId;serial=1;preedit=@{text=@(65);cursor=1;attributes=@(0)}};Check (-not $duplicate.accepted) 'Duplicate accepted';$gap=Send @{kind='commit';composition=$script:imeId;serial=3;text=@(66)};Check (-not $gap.accepted) 'Missing serial accepted';$null=Commit '一';$late=Send @{kind='commit';composition=$script:imeId;serial=2;text=@(67)};Check (-not $late.accepted) 'Duplicate commit accepted';Check ((Text) -ceq '一') ('Duplicate changed text: '+(Text));Text}
  Case 'empty-composition-cancel' {Seed 'abc' 1 1;Begin;$null=Update '';$null=Must (Send @{kind='cancel';composition=$script:imeId;serial=2});Check ((Text) -ceq 'abc') 'Empty cancellation changed text';Text}
  Case 'empty-commit-preserves-surrounding' {Seed 'abc' 1 1;Begin;$null=Update 'x';$null=Commit '';Check ((Text) -ceq 'abc') 'Empty commit changed surrounding';Text}
  Case 'multiline-and-rtl' {Seed '';Begin;$null=Update "第一行`r`nمرحبا";$null=Commit "第一行`r`nمرحبا";Check ((Text).Contains('مرحبا')) 'RTL missing';Text}
  Case 'read-only-refusal' {$null=[TsfFocus]::SendMessageW([IntPtr]$f.edit,0xCF,[IntPtr]1,[IntPtr]0);try{$r=Snapshot;Check (-not $r.context.supported) 'Read-only context advertised writable';$r.context}finally{$null=[TsfFocus]::SendMessageW([IntPtr]$f.edit,0xCF,[IntPtr]0,[IntPtr]0)}}
  Case 'password-refusal' {$null=[TsfFocus]::SendMessageW([IntPtr]$f.edit,0xCC,[IntPtr]42,[IntPtr]0);try{$r=Snapshot;Check (-not $r.context.supported) 'Password context advertised writable';$r.context}finally{$null=[TsfFocus]::SendMessageW([IntPtr]$f.edit,0xCC,[IntPtr]0,[IntPtr]0)}}
  Case 'external-edit-preserved' {Seed 'original';Begin;$null=Update 'preedit';Seed 'external' 8 8;$null=Must (Send @{kind='abort';composition=$script:imeId});Check ((Text) -ceq 'external') ('External text lost: '+(Text));Text}
  Case 'detach-cancels-preedit' {Seed 'original' 0 0;Begin;$null=Update 'temporary';$p.StandardInput.WriteLine('detach');$p.StandardInput.Flush();$r=ReadReply;Check $r.accepted 'Detach failed';if(-not $p.WaitForExit(8000)){throw 'Detach deadline'};Check ((Text) -ceq 'original') ('Detach text: '+(Text));Text}
 }finally{if(-not $p.HasExited){$p.StandardInput.Close();if(-not $p.WaitForExit(8000)){$p.Kill()}}}
}
$records.ToArray()
