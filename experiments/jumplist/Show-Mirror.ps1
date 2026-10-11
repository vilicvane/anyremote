# Simplified acceptance UI; the lab VM management channel is intentionally not
# the product transport. Only the two captured, owned fixture commands execute.
param([Parameter(Mandatory)][string]$Record,[switch]$SelfTest,[string]$Evidence)
$ErrorActionPreference='Stop'
$repo=(Resolve-Path "$PSScriptRoot/../..").Path
$run=Get-Content -LiteralPath $Record -Raw|ConvertFrom-Json
if($run.directory -notmatch '^C:\\AnyRemoteLab\\jumplist-20261011\\cases-[0-9]+\\late$'){throw 'Unexpected owned directory'}
if($run.app_id -notmatch '^AnyRemote\.Lab\.JumpList\.[0-9a-f]{32}$'){throw 'Unexpected owned AppID'}
$env:ANYREMOTE_LAB_CONFIG=(Resolve-Path "$repo/artifacts/appsandbox-migration/lab-config.json").Path
Add-Type -AssemblyName System.Windows.Forms,System.Drawing
$form=[Windows.Forms.Form]::new();$form.Text='AnyRemote - Jump List';$form.ClientSize=[Drawing.Size]::new(700,475)
$label=[Windows.Forms.Label]::new();$label.SetBounds(15,15,670,65)
$label.Text="Captured remote Jump List (publication v2)`nThese buttons launch the original fixture links in the VM. Host does not run remote paths."
$form.Controls.Add($label)
$panel=[Windows.Forms.FlowLayoutPanel]::new();$panel.SetBounds(15,85,670,245);$panel.FlowDirection='TopDown';$panel.WrapContents=$false;$panel.AutoScroll=$true;$form.Controls.Add($panel)
$status=[Windows.Forms.TextBox]::new();$status.Multiline=$true;$status.ReadOnly=$true;$status.SetBounds(15,345,670,110);$form.Controls.Add($status)
$script:results=@();$script:buttons=@{}
function InvokeRemote([string]$Token) {
 if($Token-notin@('alpha','beta')){throw 'Unsupported fixture token'}
 $guest=Get-Content "$PSScriptRoot/Invoke-FixtureTask.ps1" -Raw
 $guest=$guest.Replace('__DIRECTORY__',$run.directory).Replace('__TOKEN__',$Token)
 $result=& "$repo/research/scripts/Invoke-LabInteractiveTask.ps1" -SessionId 1 -Script $guest -TimeoutSeconds 30
 $script:results+=,$result
 $status.Text="Remote command: $Token`r`nReceipts: $($result.before) -> $($result.after)`r`nExecuted PID: $($result.receipt.pid)`r`nWorking directory: $($result.receipt.working_directory)"
 if($Evidence){@{app_id=$run.app_id;results=$script:results;restored_snapshot=$run.snapshot;pid=$PID}|ConvertTo-Json -Depth 20|Set-Content -LiteralPath $Evidence}
}
foreach($part in $run.snapshot.parts) {
 if($part.kind -notin@('category','tasks')){continue}
 $heading=[Windows.Forms.Label]::new();$heading.Text=if($part.kind-eq'category'){$part.title}else{'Tasks'};$heading.Width=640;$panel.Controls.Add($heading)
 foreach($item in $part.captured.items) {
  if($item.separator){continue}
  $token=if($item.arguments -match ' (alpha|beta)$'){$Matches[1]}else{throw 'Unexpected captured arguments'}
  if($item.arguments-ne('task "'+$run.directory+'" '+$token)){throw 'Captured command binding mismatch'}
  $button=[Windows.Forms.Button]::new();$button.Text=$item.title;$button.Tag=$token;$button.Size=[Drawing.Size]::new(220,34)
  $button.add_Click({param($sender,$event)try{InvokeRemote $sender.Tag}catch{$status.Text=$_.ToString();if($SelfTest){throw}}})
  $panel.Controls.Add($button);$script:buttons[$token]=$button
 }
}
if($SelfTest){$form.add_Shown({
 try {
  $script:buttons.alpha.PerformClick();$script:buttons.beta.PerformClick()
  if($script:results.Count-ne2){throw 'Both visible button handlers must execute'}
 }
 catch {if($Evidence){@{error=$_.ToString();stack=$_.ScriptStackTrace}|ConvertTo-Json|Set-Content -LiteralPath $Evidence}}
 finally {$form.Close()}
})}
[Windows.Forms.Application]::Run($form)
