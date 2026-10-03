param(
 [ValidateSet('Activate','Run')][string]$Phase='Run',
 [Parameter(Mandatory)][ValidateSet('Pinyin','Japanese','Korean')][string]$Language,
 [string]$WindowHelpers='C:\AnyRemoteLab\scripts\thirdparty-window-diagnostics-v2.ps1'
)
$ErrorActionPreference='Stop'
if($env:COMPUTERNAME -cne 'ANYREMOTE-LAB'){throw 'Dedicated VM only'}
. "$PSScriptRoot/NativeInput.ps1"
. "$PSScriptRoot/RecorderTools.ps1"
. $WindowHelpers
$w=[LabWindows]::Read($client.hwnd)
[TsfFocus]::Click($client.hwnd,$client.pid,($w.ClientX+150),($w.ClientY+150))
if($Phase -eq 'Activate'){
 # Run this phase separately: a successful TSF activation call does not mean
 # the system IME has finished switching its asynchronous UI/input mode.
 Diagnostic system_ime_activate (@{Pinyin=0x0804;Japanese=0x0411;Korean=0x0412}[$Language])
 Diagnostic system_ime_open
 return
}
$cases=[Collections.Generic.List[object]]::new()
function Keys([string]$text){foreach($ch in $text.ToUpperInvariant().ToCharArray()){[TsfFocus]::PressKey([ushort]$ch)}}
function Events { @(Get-Content ($client.out+'\local-ime-record.jsonl')|ForEach-Object {$_|ConvertFrom-Json}) }
function Test([string]$name,[scriptblock]$test){
 $before=@(Events);$last=if($before.Count){$before[-1].seq}else{0}
 try{
  $result=& $test
  $events=@(Events|Where-Object seq -gt $last)
  $commits=@($events|Where-Object {$_.event.operation.kind -eq 'commit'}|ForEach-Object {[string]::new([char[]]$_.event.operation.text)})
  $expected=@{
   'pinyin-select-native-candidate'=@('你好');'pinyin-escape-cancels'=@();'pinyin-backspace-and-enter'=@('ab');
   'pinyin-cursor-movement'=@('中文');'pinyin-consecutive-commits'=@('你','好','测试');
   'japanese-convert-and-commit'=@('日本語');'japanese-escape-cancels'=@();'japanese-segment-navigation'=@('今日はいい天気です');
   'korean-partial-result-and-next-composition'=@('한','글');'korean-backspace-and-finish'=@('ㄱ')
  }[$name]
  if(($commits|ConvertTo-Json -Compress) -cne ($expected|ConvertTo-Json -Compress)){throw "Unexpected committed strings: $($commits -join '|')"}
  $cases.Add(@{case=$name;passed=$true;data=$result;events=$events;commits=$commits})
 }catch{$cases.Add(@{case=$name;passed=$false;error=$_.ToString()});[TsfFocus]::PressKey(27)}
}
try{
 Diagnostic system_ime_open
 if($Language -eq 'Japanese'){[TsfFocus]::PressKey(0x16)} # Explicit IME On, like the native Japanese key.
 . "$PSScriptRoot/${Language}Cases.ps1"
}finally{Diagnostic system_ime_finish}
$cases.ToArray()
