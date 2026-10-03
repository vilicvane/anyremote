param([Parameter(Mandatory)][string]$Launch)
$ErrorActionPreference='Stop'
. "$PSScriptRoot/LabIsolatedClient.ps1"
Add-Type @'
using System;using System.IO;using System.Threading;
public sealed class InputStateGate:IDisposable {
 readonly AutoResetEvent e=new AutoResetEvent(false);readonly FileSystemWatcher w;
 public InputStateGate(string p){w=new FileSystemWatcher(p,"client-status.json");w.Changed+=(_,a)=>e.Set();w.Created+=(_,a)=>e.Set();w.Renamed+=(_,a)=>e.Set();w.EnableRaisingEvents=true;}
 public bool Wait(int ms)=>e.WaitOne(ms);public void Dispose(){w.Dispose();e.Dispose();}
}
'@
$d=Get-Content $Launch -Raw|ConvertFrom-Json
if($d.desktop -notlike 'AnyRemoteValidation-*'){throw 'Only an isolated test desktop is allowed'}
$gate=[InputStateGate]::new($d.out);$checks=[Collections.Generic.List[object]]::new()
function Wait-State([scriptblock]$test,[string]$label){
 $clock=[Diagnostics.Stopwatch]::StartNew()
 while($true){$s=$null;try{$s=Get-Content ($d.out+'/client-status.json') -Raw|ConvertFrom-Json}catch{};if($s -and (& $test $s)){return $s};$left=10000-[int]$clock.ElapsedMilliseconds;if($left -le 0){throw "State deadline: $label; title=$($s.window.title); error=$($s.input_error)"};$null=$gate.Wait($left)}
}
function Receipt($s){if($s.window.title -match '^Receipt (\{.*\})'){return $Matches[1]|ConvertFrom-Json};return $null}
function Button([uint32]$msg,[uint64]$wp,[int]$button,[int]$buttons,[int]$held){
 $null=[IsolatedViewer]::SendOn($d.desktop,$d.hwnd,$msg,$wp,([long]400 -bor ([long]400 -shl 16)))
 $s=Wait-State {param($s) $r=Receipt $s;$r -and $r.trusted -and $r.button -eq $button -and $r.buttons -eq $buttons -and $s.pointer_state.buttons -eq $held} "button $msg/$button/$buttons"
 $checks.Add(@{message=$msg;receipt=(Receipt $s);pointer=$s.pointer_state})
}
try {
 $null=Wait-State {param($s)$s.viewport_ready -and $s.keyboard_state.synchronized} 'initial pixels'
 # Client messages on the hidden desktop; the physical host pointer is never moved.
 Button 0x201 1 0 1 1
 Button 0x204 3 2 3 3
 Button 0x202 2 0 2 2
 Button 0x205 0 2 0 0
 Button 0x207 16 1 4 4
 Button 0x208 0 1 0 0
 # Edge consumes side buttons as browser history commands, before DOM mouse events.
 foreach($case in @(@{down=65568;up=65536;held=8;title='*AnyRemote Chromium*'},@{down=131136;up=131072;held=16;title='*receipt*'})){
  $point=([long]400 -bor ([long]400 -shl 16))
  $null=[IsolatedViewer]::SendOn($d.desktop,$d.hwnd,0x20b,$case.down,$point)
  $s=Wait-State {param($s)$s.pointer_state.buttons -eq $case.held} 'side button DOWN'
  $checks.Add(@{side_button=$case.held;pointer=$s.pointer_state})
  $null=[IsolatedViewer]::SendOn($d.desktop,$d.hwnd,0x20c,$case.up,$point)
  $s=Wait-State {param($s)$s.pointer_state.buttons -eq 0 -and $s.window.title -like $case.title} 'browser history receipt'
  $checks.Add(@{side_button=$case.held;history_receipt=$s.window.title})
 }
 $point=[IsolatedViewer]::PointOn($d.desktop,$d.hwnd,400,400)
 foreach($case in @(@{msg=0x20a;delta=-30;axis='dy';sign=1},@{msg=0x20a;delta=120;axis='dy';sign=-1},@{msg=0x20e;delta=30;axis='dx';sign=1},@{msg=0x20e;delta=-120;axis='dx';sign=-1})){
  $wp=[uint64](([long]$case.delta -band 65535) -shl 16)
  $null=[IsolatedViewer]::SendOn($d.desktop,$d.hwnd,$case.msg,$wp,$point)
  $s=Wait-State {param($s)$r=Receipt $s;$r -and $r.type -eq 'wheel' -and $r.trusted -and $r.($case.axis)*$case.sign -gt 0} 'wheel receipt'
  $checks.Add(@{wheel=$case;receipt=(Receipt $s)})
 }
 @{success=$true;checks=$checks}|ConvertTo-Json -Depth 12|Set-Content (Join-Path $d.out 'native-input-tests.json')
 'Native client five-button, chord, vertical/horizontal wheel receipts passed'
}catch{@{success=$false;error=$_.ToString();checks=$checks}|ConvertTo-Json -Depth 12|Set-Content (Join-Path $d.out 'native-input-tests.json');throw}finally{
 # Cancel connection-owned input even when an assertion fails halfway through a chord.
 $null=[IsolatedViewer]::SendOn($d.desktop,$d.hwnd,0x8,0,0)
 $gate.Dispose()
}
