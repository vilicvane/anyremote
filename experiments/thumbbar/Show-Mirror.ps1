# A deliberately simple acceptance UI. The VM management channel is slow and
# is not a proposed product transport. Only the owned thumbbar fixture is allowed.
param([Parameter(Mandatory)][string]$Record,[switch]$SelfTest,[switch]$ProgressOnly,[string]$Evidence)
$ErrorActionPreference='Stop'
Add-Type -AssemblyName System.Windows.Forms,System.Drawing
$repo=(Resolve-Path "$PSScriptRoot/../..").Path
$run=Get-Content -LiteralPath $Record -Raw|ConvertFrom-Json
if($run.guest_directory -notmatch '^C:\\AnyRemoteLab\\thumbbar-[A-Za-z0-9-]+$'){throw 'Unexpected guest directory'}
if(-not$ProgressOnly -and $run.observed_from_first_publication -ne $true){throw 'The toolbar viewer requires observation before first publication'}
if($run.log -and -not$run.log.StartsWith($run.guest_directory+'\')){throw 'Unexpected log path'}
$script:snapshot=$null
Add-Type -Path "$PSScriptRoot/Progress-Presenter.cs" -ReferencedAssemblies @('System.Windows.Forms','System.Drawing','System.Runtime','System.ComponentModel.Primitives','System.Windows.Forms.Primitives')
$form=[LabProgressForm]::new();$form.Text=if($ProgressOnly){'AnyRemote - Taskbar Progress'}else{'AnyRemote - Thumbnail Toolbar'};$form.ClientSize=[Drawing.Size]::new(670,490)
$panel=[Windows.Forms.FlowLayoutPanel]::new();$panel.Location=[Drawing.Point]::new(15,15);$panel.Size=[Drawing.Size]::new(640,160);$form.Controls.Add($panel)
$status=[Windows.Forms.Label]::new();$status.Location=[Drawing.Point]::new(15,220);$status.Size=[Drawing.Size]::new(640,40);$form.Controls.Add($status)
$tooltip=[Windows.Forms.ToolTip]::new()
$update=[Windows.Forms.Button]::new();$update.Text='Change remote state';$update.Location=[Drawing.Point]::new(15,180);$update.Width=170;$form.Controls.Add($update)
$replace=[Windows.Forms.Button]::new();$replace.Text='Replace remote icons';$replace.Location=[Drawing.Point]::new(200,180);$replace.Width=170;$form.Controls.Add($replace)
$script:buttons=@{}
$script:images=@()
$progressLabel=[Windows.Forms.Label]::new();$progressLabel.Location=[Drawing.Point]::new(15,280);$progressLabel.Size=[Drawing.Size]::new(640,70);$form.Controls.Add($progressLabel)
$progressButtons=[Windows.Forms.FlowLayoutPanel]::new();$progressButtons.Location=[Drawing.Point]::new(15,355);$progressButtons.Size=[Drawing.Size]::new(640,100);$form.Controls.Add($progressButtons)
$script:progressControls=@{}
foreach($option in @(@('No progress','state','0'),@('Busy','state','1'),@('Normal','state','2'),@('Error','state','4'),@('Paused','state','8'),@('25%','value','25'),@('75%','value','75'),@('100%','value','100'),@('Refresh','refresh',''))) {
 $button=[Windows.Forms.Button]::new();$button.Text=$option[0];$button.Width=110;$button.Height=35;$button.Tag=$option
 $button.add_Click({param($sender,$event) InvokeAction $sender.Tag[1] $sender.Tag[2]})
 $progressButtons.Controls.Add($button);$script:progressControls[$option[0]]=$button
}
if($ProgressOnly) {
 $panel.Visible=$false;$update.Visible=$false;$replace.Visible=$false;$status.Visible=$false
 $progressLabel.Location=[Drawing.Point]::new(15,15);$progressLabel.Height=95
 $progressButtons.Location=[Drawing.Point]::new(15,115);$form.ClientSize=[Drawing.Size]::new(670,235)
}
function RenderProgress {
 if(-not$script:snapshot){return}
 $progress=$script:snapshot.progress.([string]$run.hwnd)
 $state=$progress.state
 $flags=@{none=0;indeterminate=1;normal=2;error=4;paused=8}
 $known=$null-ne$state -and $flags.ContainsKey([string]$state)
 $hasValue=$known -and $null-ne$progress.value -and [uint64]$progress.value.total-gt0 -and $state-notin@('none','indeterminate')
 $value=if($progress.value){"$($progress.value.completed) / $($progress.value.total)"}else{'unknown / not applicable'}
 $progressLabel.Text="Remote state: $(if($known){$state}else{'unknown'})`nRemote value: $value`nThe taskbar button below mirrors this state. Updates use the lab management channel."
 if($known) {
  $completed=if($hasValue){[uint64]$progress.value.completed}else{[uint64]0}
  $total=if($hasValue){[uint64]$progress.value.total}else{[uint64]0}
  $form.Present([uint32]$flags[$state],$hasValue,$completed,$total)
 } else {$form.Present(0,$false,0,0)}
 if($Evidence -and $form.TaskbarIsReady) {
  @{source=$progress;applied_state=$form.AppliedState;applied_value=$form.AppliedValue;pid=$PID;hwnd=$form.Handle.ToInt64()}|
   ConvertTo-Json -Depth 5|Set-Content -LiteralPath $Evidence
 }
}
$form.add_TaskbarReady({RenderProgress})
function Picture($pixels) {
 $plane=$pixels.color
 if(-not$plane){throw 'This small viewer displays color icons only; the Rust probe also tests monochrome masks'}
 $bitmap=[Drawing.Bitmap]::new([int]$plane.width,[int]$plane.height,[Drawing.Imaging.PixelFormat]::Format32bppPArgb)
 $locked=$bitmap.LockBits([Drawing.Rectangle]::new(0,0,$bitmap.Width,$bitmap.Height),[Drawing.Imaging.ImageLockMode]::WriteOnly,[Drawing.Imaging.PixelFormat]::Format32bppPArgb)
 try {[Runtime.InteropServices.Marshal]::Copy([byte[]]$plane.bgra,0,$locked.Scan0,$plane.bgra.Count)}finally{$bitmap.UnlockBits($locked)}
 $script:images+=,$bitmap
 return $bitmap
}
function Render {
 foreach($control in @($panel.Controls)){$control.Dispose()};$panel.Controls.Clear()
 foreach($image in $script:images){$image.Dispose()};$script:images=@();$script:buttons=@{}
 foreach($item in $script:snapshot.toolbar.buttons) {
  $box=[Windows.Forms.Panel]::new();$box.Size=[Drawing.Size]::new(195,145)
  $button=[Windows.Forms.Button]::new();$button.Size=[Drawing.Size]::new(180,75);$button.Tag=[uint32]$item.id
  $pixels=$item.icon
  if(-not$pixels -and $null-ne$item.bitmap -and $script:snapshot.toolbar.images){$pixels=$script:snapshot.toolbar.images[$item.bitmap]}
  if($pixels){$button.Image=Picture $pixels}
  $button.Enabled=$script:snapshot.toolbar.complete -and $null-ne$item.flags -and ($item.flags-band17)-eq0
  $label=[Windows.Forms.Label]::new();$label.Location=[Drawing.Point]::new(0,80);$label.Size=[Drawing.Size]::new(185,60)
  $tip=if($null-ne$item.tip){-join($item.tip|ForEach-Object {[char]$_})}else{'(unknown tooltip)'}
  $label.Text="ID $($item.id)`n$tip`nFlags: $($item.flags)"
  $tooltip.SetToolTip($button,$tip)
  $box.Controls.Add($button);$box.Controls.Add($label);$panel.Controls.Add($box)
  $box.Visible=($item.flags-band8)-eq0
  $button.add_Click({param($sender,$event) InvokeAction 'click' ([string]$sender.Tag)})
  $script:buttons[[string]$item.id]=$button
 }
 $last=@($script:snapshot.clicks)|Select-Object -Last 1
 $status.Text="Original window: $($script:snapshot.hwnd)  |  Clicks received: $(@($script:snapshot.clicks).Count)  |  Last ID: $($last.id)"
 RenderProgress
}
function InvokeAction([string]$Action,[string]$Value='') {
 if($Action -notin @('refresh','click','update','list','state','value')){throw 'Unexpected action'}
 if($Action-eq'click' -and $Value-notmatch '^\d{1,5}$'){throw 'Invalid ID'}
 if($Action-eq'state' -and $Value-notin@('0','1','2','4','8')){throw 'Invalid state'}
 if($Action-eq'value' -and $Value-notin@('25','75','100')){throw 'Invalid test progress'}
 $form.Enabled=$false;$status.Text='Waiting for the lab VM...';$status.Refresh()
 try {
  $guest=@'
$ErrorActionPreference='Stop'
$p=Get-Process -Id __PID__
if($p.ProcessName-ne'thumbbar-fixture' -or $p.StartTime.ToUniversalTime().Ticks-ne__TICKS__){throw 'Source process changed'}
$dir='__DIR__'
function RunNative([string]$Name,[string[]]$Arguments) {
 $si=[Diagnostics.ProcessStartInfo]::new("$dir\$Name")
 $si.UseShellExecute=$false;$si.CreateNoWindow=$true;$si.RedirectStandardError=$true;$si.RedirectStandardOutput=$true
 foreach($arg in $Arguments){$si.ArgumentList.Add($arg)}
 $child=[Diagnostics.Process]::Start($si);$output=$child.StandardOutput.ReadToEndAsync();$errorOutput=$child.StandardError.ReadToEndAsync()
 if(-not$child.WaitForExit(10000)){throw 'Native command deadline'}
 if($child.ExitCode-ne0){throw $errorOutput.Result}
}
if('__ACTION__'-ne'refresh') {
 $args=@('__ACTION__','__HWND__','__VALUE__')
 if('__ACTION__'-eq'value'){$args+=,'100'}
 RunNative 'thumbbar-control.exe' $args
}
$exportArgs=@('__LOG__',"$dir\mirror.json")
if('__EARLY__'-eq'True'){$exportArgs+=,'--from-first-publication'}
RunNative 'thumbbar-export.exe' $exportArgs
[IO.File]::ReadAllText("$dir\mirror.json")
'@
  $guest=$guest.Replace('__PID__',[string]$run.pid).Replace('__TICKS__',[string]$run.start_ticks).Replace('__DIR__',$run.guest_directory).Replace('__ACTION__',$Action).Replace('__HWND__',[string]$run.hwnd).Replace('__VALUE__',$Value)
  $log=if($run.log){$run.log}else{"$($run.guest_directory)\$($run.pid).jsonl"}
  $guest=$guest.Replace('__LOG__',$log).Replace('__EARLY__',[string]$run.observed_from_first_publication)
  $payload=[Convert]::ToBase64String([Text.Encoding]::UTF8.GetBytes($guest))
  $config=$run.lab_config.Replace("'","''");$root=$repo.Replace("'","''")
  $command=@"
`$ErrorActionPreference='Stop'
`$env:ANYREMOTE_LAB_CONFIG='$config'
`$script=[Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('$payload'))
`$result=& '$root/research/scripts/Invoke-LabInteractiveTask.ps1' -SessionId $($run.session_id) -Script `$script -TimeoutSeconds 25
`$result|Select-Object -Last 1
"@
  $si=[Diagnostics.ProcessStartInfo]::new((Get-Command pwsh.exe).Source)
  $si.UseShellExecute=$false;$si.CreateNoWindow=$true;$si.RedirectStandardOutput=$true;$si.RedirectStandardError=$true
  $encoded=[Convert]::ToBase64String([Text.Encoding]::Unicode.GetBytes($command))
  $si.Arguments='-NoProfile -EncodedCommand '+$encoded
  $p=[Diagnostics.Process]::Start($si);$stdout=$p.StandardOutput.ReadToEndAsync();$stderr=$p.StandardError.ReadToEndAsync()
  if(-not$p.WaitForExit(45000)){throw 'VM command outcome unknown; inspect lab logs'}
  if($p.ExitCode-ne0){throw $stderr.Result}
  $script:snapshot=$stdout.Result|ConvertFrom-Json
  Render
 } finally {$form.Enabled=$true}
}
$update.add_Click({InvokeAction update})
$replace.add_Click({InvokeAction list})
InvokeAction refresh
if($SelfTest -and $ProgressOnly) {
 $form.Show();[Windows.Forms.Application]::DoEvents()
 $restored=$script:snapshot.progress.([string]$run.hwnd)
 foreach($step in @(@('Busy','indeterminate',1),@('25%','normal',2),@('Paused','paused',8),@('75%','paused',8),@('Error','error',4),@('Normal','normal',2),@('100%','normal',2),@('No progress','none',0))) {
  $script:progressControls[$step[0]].PerformClick();[Windows.Forms.Application]::DoEvents()
  $actual=$script:snapshot.progress.([string]$run.hwnd)
  if($actual.state-ne$step[1] -or -not$form.TaskbarIsReady -or $form.AppliedState-ne$step[2]){throw "Progress state did not reach local taskbar: $($step[0])"}
  if($step[0]-like '*%' -and $form.AppliedValue-ne($step[0].TrimEnd('%')+'/100')){throw 'Progress value mismatch'}
 }
 $script:progressControls['75%'].PerformClick();[Windows.Forms.Application]::DoEvents()
 @{passed=$true;restored=$restored;applied_state=$form.AppliedState;applied_value=$form.AppliedValue}|ConvertTo-Json -Depth 5
} elseif($SelfTest) {
 $form.Show();[Windows.Forms.Application]::DoEvents()
 $before=@($script:snapshot.clicks).Count
 $script:buttons['701'].PerformClick()
 if(@($script:snapshot.clicks).Count-ne($before+1) -or $script:snapshot.clicks[-1].id-ne701){throw 'Host click did not reach original window'}
 $beforeEnabled=$script:buttons['11'].Enabled
 $update.PerformClick()
 if($script:buttons['11'].Enabled-eq$beforeEnabled -or $script:snapshot.toolbar.buttons[0].flags-ne0){throw 'Partial update did not merge correctly'}
 $beforeImages=$script:snapshot.toolbar.images|ConvertTo-Json -Depth 8 -Compress
 $replace.PerformClick()
 if(($script:snapshot.toolbar.images|ConvertTo-Json -Depth 8 -Compress)-eq$beforeImages){throw 'Replacement images did not reach Host'}
 @{passed=$true;clicks=@($script:snapshot.clicks).Count;last_id=$script:snapshot.clicks[-1].id;order=@($script:snapshot.toolbar.buttons|ForEach-Object id)}|ConvertTo-Json
} else {[Windows.Forms.Application]::Run($form)}
foreach($image in $script:images){$image.Dispose()};$tooltip.Dispose();$form.Dispose()
