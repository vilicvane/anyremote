#Requires -Version 7.0
param(
 [Parameter(Mandatory)][string]$ClientLaunch,
 [Parameter(Mandatory)][string]$ApplicationRecord,
 [Parameter(Mandatory)][string]$Out
)
# Host-side driver for a never-activated client desktop and a dedicated VM page.
# Synthetic WM_DPICHANGED exercises the client handler; the VM must report a real
# native DPI transition. This does not claim physical host monitor movement.
$ErrorActionPreference='Stop'
. "$PSScriptRoot/../LabIsolatedClient.ps1"
$client=Get-Content -LiteralPath $ClientLaunch -Raw|ConvertFrom-Json
$app=Get-Content -LiteralPath $ApplicationRecord -Raw|ConvertFrom-Json
if(-not $client.desktop.StartsWith('AnyRemoteValidation-')){throw 'Hidden test desktop required'}
if(Test-Path -LiteralPath $Out){throw 'Use a fresh result file'}
$records=[Collections.Generic.List[object]]::new()
function State {
 $f=[IO.File]::Open((Join-Path $client.out 'client-status.json'),'Open','Read',([IO.FileShare]::ReadWrite -bor [IO.FileShare]::Delete))
 try{$r=[IO.StreamReader]::new($f);$r.ReadToEnd()|ConvertFrom-Json}finally{if($r){$r.Dispose()}else{$f.Dispose()}}
}
function WaitState([scriptblock]$predicate){
 $w=[IO.FileSystemWatcher]::new($client.out,'client-status.json');$w.EnableRaisingEvents=$true
 $deadline=[DateTime]::UtcNow.AddSeconds(15)
 try{while($true){$v=State;if(& $predicate $v){return $v};$left=[int]($deadline-[DateTime]::UtcNow).TotalMilliseconds;if($left -le 0){throw ('Client condition expired: '+($v|ConvertTo-Json -Depth 15 -Compress))};$null=$w.WaitForChanged([IO.WatcherChangeTypes]::All,$left)}}finally{$w.Dispose()}
}
function Ime([string]$action,[string]$text=''){
 $v=State
 $data=@{action=$action;source_pid=$v.source_pid;source_hwnd=$v.source_hwnd;commit_id=[Guid]::NewGuid().ToString('N');utf16=@($text.ToCharArray()|ForEach-Object{[int]$_});cursor=$text.Length;attributes=@(0)*$text.Length}|ConvertTo-Json -Compress
 if([IsolatedViewer]::ImeOn($client.desktop,$client.pid,$client.hwnd,$data) -ne 1){throw "Client refused $action"}
}
function Dom($state=(State)) {
 $match=[regex]::Match($state.window.title,'^AnyRemoteDpi:([A-Za-z0-9+/=]+)')
 if(-not $match.Success){throw 'Dedicated DPI IME fixture required'}
 $d=[Text.Encoding]::UTF8.GetString([Convert]::FromBase64String($match.Groups[1].Value))|ConvertFrom-Json
 @{dom=$d;window=@{Dpi=[int]($d.dpr*96)}}
}
function WaitDom([string]$text,[bool]$composing){
 $s=WaitState {param($v) $d=(Dom $v).dom;$d.text -ceq $text -and $d.composing -eq $composing}
 Dom $s
}
function Check([bool]$ok,[string]$why){if(-not $ok){throw $why}}
function SetDpi([int]$dpi){
 $before=(State).viewport.request_generation
 $null=[IsolatedViewer]::DpiOn($client.desktop,$client.pid,$client.hwnd,$dpi)
 WaitState {param($v) $v.viewport.request_generation -gt $before -and $v.viewport_ready -and $v.geometry.actual_dpi -eq $dpi -and -not $v.geometry.dpi_mismatch -and $v.remote_ime.supported}
}
function Record([string]$name,$data){$records.Add(@{case=$name;passed=$true;data=$data});$records|ConvertTo-Json -Depth 24|Set-Content -LiteralPath $Out}
$initial=WaitState {param($v) $v.connected -and $v.viewport_ready -and $v.geometry.actual_dpi -eq 192 -and $v.remote_ime.supported -and $v.window.title -match '^AnyRemoteDpi:' -and (Dom $v).dom.text -ceq ''}
Check ($initial.source_pid -eq $app.pid -and $initial.source_hwnd -eq $app.window.Hwnd) 'Selected test APP identity changed'
$beforeDom=Dom
Check ($beforeDom.dom.active -eq 'plain' -and $beforeDom.dom.text -ceq '') 'Fixture plain field must start empty'
$script:expected=''
try {
 foreach($dpi in @(96,144,192)){
  $v=SetDpi $dpi
  $word="联合$dpi"+'😀'
  Ime ime_begin;Ime ime_update $word
  $preedit=WaitState {param($s) $a=$s.local_ime.anchor_client_rect;$c=$s.caret;$s.remote_ime.composition -and $s.remote_ime.surrounding.utf16_units -eq ($script:expected.Length+$word.Length) -and $a -and $c -and [Math]::Abs($a[0]-$c.x) -le 2 -and [Math]::Abs($a[1]-$c.y) -le 2}
  $dom=WaitDom ($script:expected+$word) $true
  Check ($dom.window.Dpi -eq $dpi) 'Browser renderer DPR does not match requested DPI'
  Check ($dom.dom.text -ceq ($script:expected+$word)) 'APP did not receive native preedit text'
  Check ($dom.dom.lastUpdate -ceq $word -and $dom.dom.composing) 'APP did not report native composition update'
  $anchor=$preedit.local_ime.anchor_client_rect;$caret=$preedit.caret
  Check ([Math]::Abs($anchor[0]-$caret.x) -le 2 -and [Math]::Abs($anchor[1]-$caret.y) -le 2) 'IME anchor differs from source caret at matching pixel size'
  Ime ime_commit $word;Ime ime_end
  $script:expected+=$word
  $v=WaitState {param($s) -not $s.remote_ime.composition -and $s.remote_ime.surrounding.utf16_units -eq $script:expected.Length}
  $committed=WaitDom $script:expected $false
  Check ($committed.dom.text -ceq $script:expected) 'Committed APP text differs'
  Record "native-ime-at-$dpi-dpi" @{geometry=$v.geometry;anchor=$anchor;caret=$caret;native_dpi=$dom.window.Dpi;utf16_units=$script:expected.Length}
 }
 Ime ime_begin;Ime ime_update '未提交'
 $null=WaitState {param($s) $s.remote_ime.composition}
 $v=SetDpi 144
 $null=WaitState {param($s) -not $s.remote_ime.composition -and -not $s.local_ime.composing}
 Check ((WaitDom $script:expected $false).dom.text -ceq $script:expected) 'DPI transition changed committed text'
 Record 'dpi-change-cancels-owned-preedit' $v.geometry
 $null=SetDpi 192
 Ime ime_begin;Ime ime_update '缩放取消'
 $null=WaitState {param($s) $s.remote_ime.composition}
 $beforeResize=State
 $old=$beforeResize.viewport.request_generation
 $null=[IsolatedViewer]::ResizeOn($client.desktop,$client.pid,$client.hwnd,($beforeResize.width+126),950)
 $v=WaitState {param($s) $s.viewport.request_generation -gt $old -and $s.viewport_ready -and -not $s.remote_ime.composition -and -not $s.local_ime.composing}
 Check ((WaitDom $script:expected $false).dom.text -ceq $script:expected) 'Resize changed committed text'
 Record 'resize-cancels-owned-preedit' $v.geometry
 foreach($mode in @(@('maximized',0xF030),@('normal',0xF120),@('minimized',0xF020),@('normal',0xF120))){
  if($mode[0] -ne 'normal'){Ime ime_begin;Ime ime_update '窗口取消';$null=WaitState {param($s) $s.remote_ime.composition}}
  $null=[IsolatedViewer]::SendOn($client.desktop,$client.hwnd,0x112,$mode[1],0)
  $v=WaitState {param($s) $s.window.mode -eq $mode[0] -and -not $s.remote_ime.composition -and -not $s.local_ime.composing -and ($mode[0] -eq 'minimized' -or $s.viewport_ready)}
  Check ((WaitDom $script:expected $false).dom.text -ceq $script:expected) 'Window mode transition changed committed text'
  Record ("window-$($mode[0])-"+$records.Count) @{geometry=$v.geometry;window=$v.window}
  if($mode[0] -eq 'normal'){
   # Restoration preserves z-order without stealing the remote foreground.
   # Clicking the restored text field reacquires its native keyboard focus.
   $null=[IsolatedViewer]::ClickOn($client.desktop,$client.hwnd,($v.width-140),[int](200*$v.geometry.actual_dpi/96))
   # Two fast restore/click cycles can form a native double click. Collapse any
   # word selection through the real raw-key path before starting composition.
   $null=WaitState {param($s) $s.remote_ime.epoch -gt 0 -and $s.keyboard_client.synchronized -and -not $s.keyboard_client.reset_pending}
   $null=[IsolatedViewer]::SendOn($client.desktop,$client.hwnd,0x100,0x23,0x014f0001)
   $null=[IsolatedViewer]::SendOn($client.desktop,$client.hwnd,0x101,0x23,0xc14f0001L)
   $null=WaitState {param($s) $s.remote_ime.supported}
  }
 }
 Ime ime_begin;Ime ime_update '恢复输入';Ime ime_commit '恢复输入';Ime ime_end
 $script:expected+='恢复输入'
 $v=WaitState {param($s) -not $s.remote_ime.composition -and $s.remote_ime.surrounding.utf16_units -eq $script:expected.Length}
 Check ((WaitDom $script:expected $false).dom.text -ceq $script:expected) 'Input after restore failed'
 Check ($v.input_rejected -eq $initial.input_rejected -and $v.input_dropped -eq $initial.input_dropped) 'Input was rejected or dropped'
 Record 'input-after-restore' @{utf16_units=$script:expected.Length;input_rejected=$v.input_rejected;input_dropped=$v.input_dropped}
}catch{
 $records.Add(@{case='failure';passed=$false;error=$_.ToString()})
 $records|ConvertTo-Json -Depth 24|Set-Content -LiteralPath $Out
 try{Ime ime_end}catch{}
 throw
}
$records|Select-Object case,passed
