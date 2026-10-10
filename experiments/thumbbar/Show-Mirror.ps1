# A deliberately simple acceptance UI. The VM management channel is slow and
# is not a proposed product transport. Only the owned thumbbar fixture is allowed.
param([Parameter(Mandatory)][string]$Record,[switch]$SelfTest)
$ErrorActionPreference='Stop'
Add-Type -AssemblyName System.Windows.Forms,System.Drawing
$repo=(Resolve-Path "$PSScriptRoot/../..").Path
$run=Get-Content -LiteralPath $Record -Raw|ConvertFrom-Json
if($run.guest_directory -notmatch '^C:\\AnyRemoteLab\\thumbbar-[A-Za-z0-9-]+$'){throw 'Unexpected guest directory'}
if($run.observed_from_first_publication -ne $true){throw 'This acceptance viewer requires a fixture observed before its first publication'}
$script:snapshot=$null
$form=[Windows.Forms.Form]::new();$form.Text='AnyRemote - Thumbnail Toolbar';$form.ClientSize=[Drawing.Size]::new(670,270)
$panel=[Windows.Forms.FlowLayoutPanel]::new();$panel.Location=[Drawing.Point]::new(15,15);$panel.Size=[Drawing.Size]::new(640,160);$form.Controls.Add($panel)
$status=[Windows.Forms.Label]::new();$status.Location=[Drawing.Point]::new(15,220);$status.Size=[Drawing.Size]::new(640,40);$form.Controls.Add($status)
$tooltip=[Windows.Forms.ToolTip]::new()
$update=[Windows.Forms.Button]::new();$update.Text='Change remote state';$update.Location=[Drawing.Point]::new(15,180);$update.Width=170;$form.Controls.Add($update)
$replace=[Windows.Forms.Button]::new();$replace.Text='Replace remote icons';$replace.Location=[Drawing.Point]::new(200,180);$replace.Width=170;$form.Controls.Add($replace)
$script:buttons=@{}
$script:images=@()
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
}
function InvokeAction([string]$Action,[string]$Value='') {
 if($Action -notin @('refresh','click','update','list')){throw 'Unexpected action'}
 if($Action-eq'click' -and $Value-notmatch '^\d{1,5}$'){throw 'Invalid ID'}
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
 RunNative 'thumbbar-control.exe' @('__ACTION__','__HWND__','__VALUE__')
}
RunNative 'thumbbar-export.exe' @("$dir\__PID__.jsonl","$dir\mirror.json",'--from-first-publication')
[IO.File]::ReadAllText("$dir\mirror.json")
'@
  $guest=$guest.Replace('__PID__',[string]$run.pid).Replace('__TICKS__',[string]$run.start_ticks).Replace('__DIR__',$run.guest_directory).Replace('__ACTION__',$Action).Replace('__HWND__',[string]$run.hwnd).Replace('__VALUE__',$Value)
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
if($SelfTest) {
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
