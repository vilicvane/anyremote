#Requires -Version 7.0
param([Parameter(Mandatory)][string]$Record,[Parameter(Mandatory)][string]$Out,[string]$NetworkRecord,[switch]$TearOut)
# Only the hidden client and the selected dedicated VM browser receive input.
$ErrorActionPreference='Stop'
. "$PSScriptRoot/LabEnvironment.ps1"
. "$PSScriptRoot/LabNetworkArguments.ps1"
. "$PSScriptRoot/LabIsolatedClient.ps1"
$run=Get-Content $Record -Raw|ConvertFrom-Json
Use-LabRecord $run
if(Test-Path $Out){throw 'Fresh evidence directory required'}
$Out=(New-Item -ItemType Directory $Out).FullName
$arguments=(Get-LabClientTransportArguments $NetworkRecord)+' --out "'+$Out+'" --frameless'
$viewer=[IsolatedViewer]::new($run.client_binary,$arguments,(Split-Path $PSScriptRoot))
$h=0;$results=[Collections.Generic.List[object]]::new()
function State {
 $f=[IO.File]::Open("$Out/client-status.json",'Open','Read',([IO.FileShare]::ReadWrite-bor[IO.FileShare]::Delete))
 $r=[IO.StreamReader]::new($f);try{$r.ReadToEnd()|ConvertFrom-Json}finally{$r.Dispose()}
}
function WaitState([scriptblock]$condition){
 $w=[IO.FileSystemWatcher]::new($Out);$w.EnableRaisingEvents=$true;$deadline=[DateTime]::UtcNow.AddSeconds(30)
 try{while($true){
  if(Test-Path "$Out/client-status.json"){$s=State;if(&$condition $s){return $s};if(-not$s.running){throw $s.message}}
  $left=[int]($deadline-[DateTime]::UtcNow).TotalMilliseconds
  if($left-le0){$s|ConvertTo-Json -Depth 15|Set-Content "$Out/timeout-state.json";throw "Multiwindow condition expired: $condition"}
  $null=$w.WaitForChanged([IO.WatcherChangeTypes]::All,$left)
 }}finally{$w.Dispose()}
}
function RecordResult([string]$name,$data){$results.Add(@{case=$name;passed=$true;data=$data});$results|ConvertTo-Json -Depth 14|Set-Content "$Out/results.json"}
function DecodeTitle([string]$title,[string]$label){
 $m=[regex]::Match($title,('AnyRemoteWindows:'+ $label +':([A-Za-z0-9+/=]+)'))
 if($m.Success){[Text.Encoding]::UTF8.GetString([Convert]::FromBase64String($m.Groups[1].Value))|ConvertFrom-Json}
}
function Key([long]$window,[int]$vk,[int]$scan,[bool]$down){
 $message=if($down){0x100}else{0x101};$flags=if($down){1L}else{0xc0000001L}
 $null=[IsolatedViewer]::SendOn($viewer.Name,$window,$message,$vk,($flags-bor($scan-shl16)))
}
function Shortcut([long]$window,[int]$vk,[int]$scan){Key $window 0x11 0x1d $true;Key $window $vk $scan $true;Key $window $vk $scan $false;Key $window 0x11 0x1d $false}
try{
 $s=WaitState {param($s) $s.connected-and$s.viewport_ready}
 $h=[IsolatedViewer]::Find($viewer.Name,$viewer.Pid)
 $null=[IsolatedViewer]::ClickOn($viewer.Name,$h,150,160)
 Shortcut $h 0x31 0x02
 $null=WaitState {param($s) $s.window.title-like'AnyRemoteWindows:root:*'}
 # Raw Ctrl+N creates a second independent native Edge window.
 $null=[IsolatedViewer]::ClickOn($viewer.Name,$h,150,160)
 Shortcut $h 0x4e 0x31
 $s=WaitState {param($s) @($s.surfaces|Where-Object{$_.pid-eq$s.source_pid-and$_.owner-eq0-and$_.ready}).Count-eq1}
 $second=$s.surfaces|Where-Object {$_.pid-eq$s.source_pid-and$_.owner-eq0}
 $windows=[IsolatedViewer]::WindowsOn($viewer.Name,$viewer.Pid)
 $secondLocal=@($windows|Where-Object Owner -eq $h)
 if($secondLocal.Count-ne1){throw 'Second browser has no unique visible client carrier'}
 $child=$secondLocal[0].Hwnd
 RecordResult 'independent-browser-window-captured' @{surface=$second;client=$secondLocal[0]}
 # A real address-bar edit must affect only the second native window.
 $null=[IsolatedViewer]::ClickOn($viewer.Name,$child,170,65)
 Shortcut $child 0x4c 0x26
 # WM_CHAR is intentionally not a physical key transport. Exercise scan codes.
 foreach($pair in @(@(0x41,0x1e),@(0x42,0x30),@(0x4f,0x18),@(0x55,0x16),@(0x54,0x14))){Key $child $pair[0] $pair[1] $true;Key $child $pair[0] $pair[1] $false}
 Key $child 0x10 0x2a $true;Key $child 0xba 0x27 $true;Key $child 0xba 0x27 $false;Key $child 0x10 0x2a $false
 foreach($pair in @(@(0x42,0x30),@(0x4c,0x26),@(0x41,0x1e),@(0x4e,0x31),@(0x4b,0x25))){Key $child $pair[0] $pair[1] $true;Key $child $pair[0] $pair[1] $false}
 Key $child 0x0d 0x1c $true;Key $child 0x0d 0x1c $false
 $s=WaitState {param($s) @($s.surfaces|Where-Object{$_.hwnd-eq$second.hwnd-and($_.title-like'*about:blank*'-or$_.title-like'Untitled*')}).Count-eq1}
 if($s.window.title-notlike'AnyRemoteWindows:root:*'){throw 'Typing in the second window changed the original APP'}
 RecordResult 'second-window-address-input-isolated' @{root=$s.window.title;surface=$s.surfaces}
 # Record the current model's limitation: an unowned second APP window is
 # represented as an owned popup, so minimizing root hides its local carrier.
 $null=[IsolatedViewer]::SendOn($viewer.Name,$h,0x112,0xf020,0)
 $s=WaitState {param($s) $s.window.mode-eq'minimized'}
 $visible=[IsolatedViewer]::WindowsOn($viewer.Name,$viewer.Pid)
 RecordResult 'root-minimize-observation' @{surfaces=$s.surfaces;visible_clients=$visible;independent_secondary_carrier_visible=@($visible|Where-Object Hwnd -eq $child).Count-gt0}
 $null=[IsolatedViewer]::SendOn($viewer.Name,$h,0x112,0xf120,0)
 $s=WaitState {param($s) $s.viewport_ready-and@($s.surfaces|Where-Object{$_.hwnd-eq$second.hwnd-and$_.ready}).Count-eq1}
 $null=WaitState {param($s) @([IsolatedViewer]::WindowsOn($viewer.Name,$viewer.Pid)|Where-Object Owner -eq $h).Count-eq1}
 $child=([IsolatedViewer]::WindowsOn($viewer.Name,$viewer.Pid)|Where-Object Owner -eq $h|Select-Object -First 1).Hwnd
 $null=[IsolatedViewer]::ClickOn($viewer.Name,$child,170,65)
 # Closing the auxiliary native browser must leave the root available.
 Shortcut $child 0x57 0x11
 $s=WaitState {param($s) $s.surfaces.Count-eq0-and$s.viewport_ready}
 RecordResult 'close-secondary-preserves-root' @{root=$s.window;keyboard=$s.keyboard_state}
 if($TearOut){
  $null=[IsolatedViewer]::ClickOn($viewer.Name,$h,150,160)
  Shortcut $h 0x54 0x14
  $s=WaitState {param($s) $s.window.title-like'New tab*'-and$s.viewport_ready}
  $guest=@'
. C:\AnyRemoteLab\scripts\thirdparty-window-diagnostics-v2.ps1
Add-Type -AssemblyName UIAutomationClient
Add-Type -AssemblyName UIAutomationTypes
$w=[LabWindows]::Read(__HWND__)
$root=[Windows.Automation.AutomationElement]::FromHandle([IntPtr]__HWND__)
$items=$root.FindAll([Windows.Automation.TreeScope]::Descendants,[Windows.Automation.PropertyCondition]::new([Windows.Automation.AutomationElement]::ControlTypeProperty,[Windows.Automation.ControlType]::TabItem))
$tab=@($items|Where-Object{$_.Current.Name -like 'New tab*' -and $_.Current.BoundingRectangle.Y -lt ($w.ClientY+60)}|Select-Object -Last 1)[0]
if(-not$tab){throw 'Native browser tab not found'}
$r=$tab.Current.BoundingRectangle
@{x=[int]($r.X+$r.Width/2-$w.ClientX);y=[int]($r.Y+$r.Height/2-$w.ClientY);name=$tab.Current.Name}
'@
  $tab=& "$PSScriptRoot/Invoke-LabInteractiveTask.ps1" -Script $guest.Replace('__HWND__',[string]$s.source_hwnd)
  $x=$tab.x;$y=$tab.y
  RecordResult 'tear-out-tab-coordinate' $tab
  $null=[IsolatedViewer]::SendOn($viewer.Name,$h,0x201,1,($x-bor($y-shl16)))
  $null=WaitState {param($s) $s.pointer_state.held}
  $count=(State).input_accepted
  $null=[IsolatedViewer]::SendOn($viewer.Name,$h,0x200,1,($x-bor(100-shl16)))
  $null=WaitState {param($s) $s.input_accepted-gt$count}
  $count=(State).input_accepted
  $null=[IsolatedViewer]::SendOn($viewer.Name,$h,0x200,1,($x-bor(300-shl16)))
  $null=WaitState {param($s) $s.input_accepted-gt$count}
  $null=[IsolatedViewer]::SendOn($viewer.Name,$h,0x202,0,($x-bor(300-shl16)))
  $s=WaitState {param($s) @($s.surfaces|Where-Object{$_.owner-eq0-and$_.ready}).Count-eq1-and-not$s.pointer_state.held}
  RecordResult 'native-tab-tear-out' @{surfaces=$s.surfaces;root=$s.window;pointer=$s.pointer_state}
  $null=WaitState {param($s) @([IsolatedViewer]::WindowsOn($viewer.Name,$viewer.Pid)|Where-Object Owner -eq $h).Count-eq1}
  $child=([IsolatedViewer]::WindowsOn($viewer.Name,$viewer.Pid)|Where-Object Owner -eq $h|Select-Object -First 1).Hwnd
  $null=[IsolatedViewer]::ClickOn($viewer.Name,$child,170,65)
  Shortcut $child 0x57 0x11
  $null=WaitState {param($s) $s.surfaces.Count-eq0-and$s.viewport_ready}
 }
 # A context menu remains a separate lifetime and closes through raw Escape.
 $pt=150-bor(300-shl16)
 $null=[IsolatedViewer]::SendOn($viewer.Name,$h,0x204,2,$pt)
 $null=[IsolatedViewer]::SendOn($viewer.Name,$h,0x205,0,$pt)
 $s=WaitState {param($s) @($s.surfaces|Where-Object ready).Count-gt0}
 RecordResult 'context-menu-after-secondary-close' $s.surfaces
 Key $h 0x1b 1 $true;Key $h 0x1b 1 $false
 $null=WaitState {param($s) $s.surfaces.Count-eq0}
}finally{
 if(-not$h){$h=[IsolatedViewer]::Find($viewer.Name,$viewer.Pid)}
 if($h){$null=[IsolatedViewer]::SendOn($viewer.Name,$h,0x10,0,0)}
 $p=Get-Process -Id $viewer.Pid -ErrorAction SilentlyContinue
 if($p-and-not$p.WaitForExit(10000)){throw 'Hidden multiwindow client did not stop'}
 $viewer.Dispose()
}
$results|Select-Object case,passed
