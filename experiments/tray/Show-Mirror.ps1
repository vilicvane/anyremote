# Acceptance UI only. Synchronous lab management RPC is deliberately not a product transport.
param([Parameter(Mandatory)][string]$Record,[switch]$SelfTest,[string]$Evidence)
$ErrorActionPreference='Stop'
Add-Type -AssemblyName System.Windows.Forms,System.Drawing
Add-Type @'
using System;using System.Runtime.InteropServices;
public static class TrayIconLifetime { [DllImport("user32.dll")] public static extern bool DestroyIcon(IntPtr icon); }
'@
$repo=(Resolve-Path "$PSScriptRoot/../..").Path
$run=Get-Content $Record -Raw|ConvertFrom-Json
if($run.guest_directory -notmatch '^C:\\AnyRemoteLab\\tray-[A-Za-z0-9-]+$' -or -not$run.log.StartsWith($run.guest_directory+'\')){throw 'Unexpected lab path'}
$form=[Windows.Forms.Form]::new();$form.Text='AnyRemote - Tray Icon';$form.ClientSize=[Drawing.Size]::new(740,430)
$iconButton=[Windows.Forms.Button]::new();$iconButton.Location=[Drawing.Point]::new(20,20);$iconButton.Size=[Drawing.Size]::new(90,75);$form.Controls.Add($iconButton)
$status=[Windows.Forms.Label]::new();$status.Location=[Drawing.Point]::new(130,20);$status.Size=[Drawing.Size]::new(580,110);$form.Controls.Add($status)
$panel=[Windows.Forms.FlowLayoutPanel]::new();$panel.Location=[Drawing.Point]::new(20,140);$panel.Size=[Drawing.Size]::new(700,200);$form.Controls.Add($panel)
$note=[Windows.Forms.Label]::new();$note.Location=[Drawing.Point]::new(20,350);$note.Size=[Drawing.Size]::new(700,70);$note.Text='The original icon is also in the local system tray (possibly under ^). Left-click reopens the source. Right-click opens its real remote menu. RPC takes seconds in this test.';$form.Controls.Add($note)
$notify=[Windows.Forms.NotifyIcon]::new();$script:bitmap=$null;$script:ownedIcon=$null;$script:snapshot=$null
function InvokeRemote([string]$Command) {
 $guest=@'
$ErrorActionPreference='Stop'
$p=Get-Process -Id __PID__
if($p.ProcessName-ne'tray-fixture'-or$p.StartTime.ToUniversalTime().Ticks-ne__TICKS__){throw 'Source process changed'}
$dir='__DIR__';$window='__HWND__'
function Run([string[]]$Arguments) {
 $si=[Diagnostics.ProcessStartInfo]::new("$dir\tray-control.exe");$si.UseShellExecute=$false;$si.CreateNoWindow=$true;$si.RedirectStandardError=$true;$si.RedirectStandardOutput=$true
 foreach($a in $Arguments){$si.ArgumentList.Add($a)}
 $p=[Diagnostics.Process]::Start($si);$o=$p.StandardOutput.ReadToEndAsync();$e=$p.StandardError.ReadToEndAsync()
 if(-not$p.WaitForExit(10000)){throw 'Command deadline'};if($p.ExitCode-ne0){throw $e.Result};$o.Result.Trim()
}
function SelectMenu([int]$Index) {
 # Starting a new interactive lab RPC can dismiss the previous popup. Reopen and
 # select in this one RPC, and require the native command/effect acknowledgement.
 & "$dir\Test-Menu.ps1" -Record (Join-Path (Split-Path '__LOG__') 'demo.json') -Out "$dir\mirror-menu-$Index.json" -Index $Index | Out-Null
}
switch('__COMMAND__') {
 tip {$null=Run @('action',$window,'2')}
 icon {$null=Run @('action',$window,'3')}
 hide-icon {$null=Run @('action',$window,'4')}
 show-icon {$null=Run @('action',$window,'5')}
 hide-window {$null=Run @('action',$window,'7')}
 left {$null=Run @('callback',$window,'4','1024','640','450')}
 menu {$null=Run @('callback',$window,'4','123','640','450')}
 cancel {$null=Run @('cancel-menu',$window)}
 first {SelectMenu 0}
 second {SelectMenu 1}
 refresh {}
 default {throw 'Unsupported operation'}
}
$si=[Diagnostics.ProcessStartInfo]::new("$dir\tray-export.exe");$si.UseShellExecute=$false;$si.CreateNoWindow=$true
$si.ArgumentList.Add('__LOG__');$si.ArgumentList.Add("$dir\mirror.json")
$p=[Diagnostics.Process]::Start($si);if(-not$p.WaitForExit(10000)-or$p.ExitCode-ne0){throw 'Export failure'}
[IO.File]::ReadAllText("$dir\mirror.json")
'@
 $guest=$guest.Replace('__PID__',[string]$run.pid).Replace('__TICKS__',[string]$run.start_ticks).Replace('__DIR__',$run.guest_directory).Replace('__HWND__',[string]$run.hwnd).Replace('__LOG__',$run.log).Replace('__COMMAND__',$Command)
 $payload=[Convert]::ToBase64String([Text.Encoding]::UTF8.GetBytes($guest))
 $script="[Console]::OutputEncoding=[Text.UTF8Encoding]::new(`$false);`$ErrorActionPreference='Stop';`$env:ANYREMOTE_LAB_CONFIG='$($run.lab_config.Replace("'","''"))';`$guest=[Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('$payload')); & '$($repo.Replace("'","''"))/research/scripts/Invoke-LabInteractiveTask.ps1' -SessionId $($run.session_id) -Script `$guest -TimeoutSeconds 30 | Select-Object -Last 1"
 $si=[Diagnostics.ProcessStartInfo]::new((Get-Command pwsh.exe).Source);$si.UseShellExecute=$false;$si.CreateNoWindow=$true;$si.RedirectStandardOutput=$true;$si.RedirectStandardError=$true
 $si.StandardOutputEncoding=[Text.UTF8Encoding]::new($false);$si.StandardErrorEncoding=[Text.UTF8Encoding]::new($false)
 $si.Arguments='-NoProfile -EncodedCommand '+[Convert]::ToBase64String([Text.Encoding]::Unicode.GetBytes($script))
 $p=[Diagnostics.Process]::Start($si);$o=$p.StandardOutput.ReadToEndAsync();$e=$p.StandardError.ReadToEndAsync()
 if(-not$p.WaitForExit(45000)){throw 'VM outcome unknown'};if($p.ExitCode-ne0){throw $e.Result}
 $script:snapshot=$o.Result|ConvertFrom-Json
 Render
}
function Render {
 $s=$script:snapshot.state
 if($script:bitmap){$iconButton.Image=$null;$script:bitmap.Dispose()};if($script:ownedIcon){$notify.Icon=$null;$script:ownedIcon.Dispose()}
 if($s.icon.color){
  $plane=$s.icon.color;$script:bitmap=[Drawing.Bitmap]::new([int]$plane.width,[int]$plane.height,[Drawing.Imaging.PixelFormat]::Format32bppPArgb)
  $locked=$script:bitmap.LockBits([Drawing.Rectangle]::new(0,0,$script:bitmap.Width,$script:bitmap.Height),[Drawing.Imaging.ImageLockMode]::WriteOnly,[Drawing.Imaging.PixelFormat]::Format32bppPArgb)
  try{[Runtime.InteropServices.Marshal]::Copy([byte[]]$plane.bgra,0,$locked.Scan0,$plane.bgra.Count)}finally{$script:bitmap.UnlockBits($locked)}
  $handle=$script:bitmap.GetHicon();try{$script:ownedIcon=[Drawing.Icon]::FromHandle($handle).Clone()}finally{[TrayIconLifetime]::DestroyIcon($handle)|Out-Null}
  $iconButton.Image=$script:bitmap;$notify.Icon=$script:ownedIcon
 }
 $notify.Text=([string]$s.tip).Substring(0,[Math]::Min(63,([string]$s.tip).Length))
 $notify.Visible=$script:snapshot.complete-and$s.present-and($s.state-band1)-eq0
 $status.Text="Captured: $($s.tip)`nOriginal ID: $($script:snapshot.identity.id)  Version: $($s.version)  Complete: $($script:snapshot.complete)`nSource HWND: $($run.hwnd)  Native local tray visible: $($notify.Visible)"
 if($Evidence){@{pid=$PID;source=$script:snapshot;local_tray_visible=$notify.Visible}|ConvertTo-Json -Depth 20|Set-Content $Evidence}
}
function Menu {
 InvokeRemote menu
 # Each fixture control reopens and selects a real native popup in one RPC;
 # guarded VM pointer input is used; generic menu reconstruction is not claimed.
 $m=[Windows.Forms.Form]::new();$m.Text='Remote native menu is open';$m.ClientSize=[Drawing.Size]::new(520,180)
 $label=[Windows.Forms.Label]::new();$label.Text='Open and choose an item in the remote native menu. These are fixture controls; each choice reopens the popup because the lab RPC can dismiss it.';$label.SetBounds(15,15,490,50);$m.Controls.Add($label)
 foreach($entry in @(@('Reopen original window','first',15),@('Update remote tooltip','second',260))){
  $b=[Windows.Forms.Button]::new();$b.Text=$entry[0];$b.Tag=$entry[1];$b.SetBounds([int]$entry[2],85,235,50);$m.Controls.Add($b)
  $b.add_Click({param($sender,$event) InvokeRemote $sender.Tag;$m.Tag='selected';$m.Close()})
 }
 $m.add_FormClosed({if($m.Tag-ne'selected'){InvokeRemote cancel}})
 $m.ShowDialog($form)|Out-Null;$m.Dispose()
}
function Action([string]$Command){$form.Enabled=$false;try{if($Command-eq'menu'){Menu}else{InvokeRemote $Command}}finally{$form.Enabled=$true}}
foreach($entry in @(@('Change tooltip','tip'),@('Change icon','icon'),@('Hide icon','hide-icon'),@('Show icon','show-icon'),@('Hide source window','hide-window'),@('Reopen source','left'),@('Remote context menu','menu'),@('Refresh snapshot','refresh'))){
 $b=[Windows.Forms.Button]::new();$b.Text=$entry[0];$b.Tag=$entry[1];$b.Size=[Drawing.Size]::new(160,60);$panel.Controls.Add($b);$b.add_Click({param($sender,$event)Action $sender.Tag})
}
$iconButton.add_MouseClick({param($sender,$event)Action $(if($event.Button-eq[Windows.Forms.MouseButtons]::Right){'menu'}else{'left'})})
$notify.add_MouseClick({param($sender,$event)Action $(if($event.Button-eq[Windows.Forms.MouseButtons]::Right){'menu'}else{'left'})})
try {
 InvokeRemote refresh
 if($SelfTest){
  InvokeRemote tip;if($script:snapshot.state.tip-ne'Changed 提示'){throw 'Tip not mirrored'}
  InvokeRemote icon;InvokeRemote hide-icon;if($notify.Visible){throw 'Icon still visible'}
  InvokeRemote show-icon;if(-not$notify.Visible){throw 'Icon not restored'}
  InvokeRemote hide-window;InvokeRemote left
  InvokeRemote menu;InvokeRemote first
  InvokeRemote menu;InvokeRemote second
  @{passed=$true;native_tray_visible=$notify.Visible;native_menu_commands=@(701,4093);source_pid=$run.pid;source_hwnd=$run.hwnd;pid=$PID}|ConvertTo-Json|Set-Content (Join-Path (Split-Path $Record) 'mirror-selftest.json')
 }else{[Windows.Forms.Application]::Run($form)}
}finally{$notify.Visible=$false;$notify.Dispose();if($script:ownedIcon){$script:ownedIcon.Dispose()};if($script:bitmap){$script:bitmap.Dispose()};$form.Dispose()}
