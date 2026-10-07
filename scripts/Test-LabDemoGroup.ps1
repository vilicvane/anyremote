#Requires -Version 7.0
param([Parameter(Mandatory)][string]$Record,[Parameter(Mandatory)][string]$Fixture,[Parameter(Mandatory)][string]$Out)
# Real clients on one never-activated desktop; no Host SendInput/SwitchDesktop.
$ErrorActionPreference='Stop'
. "$PSScriptRoot/LabEnvironment.ps1"
. "$PSScriptRoot/LabNetworkArguments.ps1"
. "$PSScriptRoot/LabIsolatedClient.ps1"
$run=Get-Content $Record -Raw|ConvertFrom-Json;Use-LabRecord $run
$fixtureData=Get-Content $Fixture -Raw|ConvertFrom-Json
if($run.members.Count-ne2){throw 'This acceptance case expects browser and privilege fixture'}
if(Test-Path $Out){throw 'Fresh evidence directory required'}
$Out=(New-Item -ItemType Directory $Out).FullName
$viewers=@();$windows=@();$clients=@();$checks=[Collections.Generic.List[object]]::new();$watcher=$null
function State([int]$i){
 try{$f=[IO.File]::Open("$Out/$i/client-status.json",'Open','Read',([IO.FileShare]::ReadWrite-bor[IO.FileShare]::Delete));$reader=[IO.StreamReader]::new($f);try{$reader.ReadToEnd()|ConvertFrom-Json}finally{$reader.Dispose()}}catch{}
}
function WaitState([int]$i,[scriptblock]$condition){
 $w=[IO.FileSystemWatcher]::new($Out);$w.IncludeSubdirectories=$true;$w.EnableRaisingEvents=$true;$end=[DateTime]::UtcNow.AddSeconds(35)
 try{while($true){$s=State $i;if($s-and(&$condition $s)){return $s};if($s-and-not$s.running){throw $s.message};$left=[int]($end-[DateTime]::UtcNow).TotalMilliseconds;if($left-le0){$s|ConvertTo-Json -Depth 12|Set-Content "$Out/timeout-$i.json";throw "Client $i condition expired: $condition"};$null=$w.WaitForChanged([IO.WatcherChangeTypes]::All,$left)}}finally{$w.Dispose()}
}
function Key([int]$i,[int]$vk,[int]$scan,[bool]$down){$flags=if($down){1L}else{0xc0000001L};$null=[IsolatedViewer]::SendOn($viewers[$i].Name,$windows[$i],$(if($down){0x100}else{0x101}),$vk,($flags-bor($scan-shl16)))}
function Shortcut([int]$i,[int]$vk,[int]$scan){$null=[IsolatedViewer]::FocusOn($viewers[$i].Name,$viewers[$i].Pid,$windows[$i]);Key $i 0x11 0x1d $true;Key $i $vk $scan $true;Key $i $vk $scan $false;Key $i 0x11 0x1d $false}
function Check([string]$name,$data){$checks.Add(@{case=$name;passed=$true;data=$data});$checks|ConvertTo-Json -Depth 12|Set-Content "$Out/results.json"}
function FixtureState {
 $g=@'
$root=Get-Content '__ROOT__' -Raw|ConvertFrom-Json
$child=Get-Content '__CHILD__' -Raw|ConvertFrom-Json
# The fixture places its edit at 16,80 DIP. Read its own physical report;
# launching an interactive observer would itself steal VM foreground.
@{root=$root;child=$child;window=@{ClientX=($root.edit[0]-16*$root.dpi/96);ClientY=($root.edit[1]-80*$root.dpi/96)}}|ConvertTo-Json -Depth 7
'@
 $reply=& "$PSScriptRoot/Invoke-LabVmRequest.ps1" -Action guestInvoke -Arguments @{script=$g.Replace('__ROOT__',$fixtureData.root.state_file).Replace('__CHILD__',$fixtureData.child.state_file)} -TimeoutSeconds 30
 $reply.output|ConvertFrom-Json
}
function ClickFixture($rect,$guest,$surface){
 $s=State 1;$local=$windows[1];$r=[IsolatedViewer]::ClientOn($viewers[1].Name,$local)
 $x=($rect[0]+$rect[2])/2-$guest.window.ClientX;$y=($rect[1]+$rect[3])/2-$guest.window.ClientY
 if($surface){$x-=$surface.rect[0];$y-=$surface.rect[1];$fw=$surface.rect[2]-$surface.rect[0];$fh=$surface.rect[3]-$surface.rect[1];$avail=$r.Bottom}
 else{$fw=$s.width;$fh=$s.height;$avail=$r.Bottom-([IsolatedViewer]::GetDpiForWindow([IntPtr]$local)*78/96)}
 $scale=[Math]::Min($r.Right/$fw,$avail/$fh)
 $null=[IsolatedViewer]::ClickOn($viewers[1].Name,$local,[int](($r.Right-$fw*$scale)/2+$x*$scale),[int](($avail-$fh*$scale)/2+$y*$scale))
}
try{
 foreach($i in 0..1){
  $args=(Get-LabClientTransportArguments $run.members[$i].network_record)+' --out "'+$Out+'/'+$i+'" --frameless --passkey-capabilities-only'+$(if($i-ne0){' --no-passkey'}else{''})
  $v=if($i-eq0){[IsolatedViewer]::new($run.client_binary,$args,(Split-Path $PSScriptRoot))}else{[IsolatedViewer]::new($run.client_binary,$args,(Split-Path $PSScriptRoot),$viewers[0].Name)}
  $viewers+=@($v)
  $null=WaitState $i {param($s)$s.connected-and$s.viewport_ready}
  $windows+=@([IsolatedViewer]::Find($v.Name,$v.Pid))
  $p=Get-Process -Id $v.Pid
  $clients+=@(@{client_pid=$p.Id;client_start_ticks=$p.StartTime.ToUniversalTime().Ticks})
 }
 $run|Add-Member clients $clients -Force
 $run|ConvertTo-Json -Depth 16|Set-Content $Record
 $pwsh=(Get-Process -Id $PID).Path
 $watcher=Start-Process $pwsh -ArgumentList @('-NoProfile','-WindowStyle','Hidden','-File',('"'+(Join-Path $PSScriptRoot 'Watch-LabThirdPartyClient.ps1')+'"'),'-Record',('"'+(Resolve-Path $Record).Path+'"')) -WindowStyle Hidden -PassThru
 $a=State 0;$b=State 1
 if($a.source_pid-eq$b.source_pid-or$b.source_pid-ne$fixtureData.pid){throw 'Source identity mismatch'}
 if($viewers[0].Name-cne$viewers[1].Name){throw 'Clients are not on the same desktop'}
 Check 'same-desktop-independent-sources' @{desktop=$viewers[0].Name;pids=@($a.source_pid,$b.source_pid);client_windows=$windows}
 # Minimize one carrier while the other continues to own live source pixels.
 $null=[IsolatedViewer]::SendOn($viewers[0].Name,$windows[0],0x112,0xf020,0)
 $null=WaitState 0 {param($s)$s.window.mode-eq'minimized'}
 $b=WaitState 1 {param($s)$s.viewport_ready}
 if([IsolatedViewer]::ModeOn($viewers[1].Name,$windows[1])-ne'normal'){throw 'Minimizing one APP affected the other'}
 Check 'minimize-isolated' @{other_mode=$b.window.mode;other_ready=$b.viewport_ready}
 $null=[IsolatedViewer]::SendOn($viewers[0].Name,$windows[0],0x112,0xf120,0)
 $null=WaitState 0 {param($s)$s.viewport_ready-and$s.window.mode-eq'normal'}
 $null=[IsolatedViewer]::ClickOn($viewers[0].Name,$windows[0],150,160)
 Shortcut 0 0x54 0x14
 $a=WaitState 0 {param($s)$s.window.title-like'New tab*'}
 if((State 1).window.title-cne$b.window.title){throw 'Browser shortcut changed the other APP'}
 Shortcut 0 0x57 0x11
 $null=WaitState 0 {param($s)$s.viewport_ready-and$s.window.title-notlike'New tab*'}
 Check 'browser-shortcuts-isolated' @{other_title=$b.window.title}
 # A modal in APP B must not disable APP A, and High input must remain scoped.
 $guest=FixtureState
 $previousCommits=$guest.child.commits
 ClickFixture $guest.root.button $guest $null
 $b=WaitState 1 {param($s)@($s.surfaces|Where-Object {$_.pid-eq$fixtureData.child.pid-and$_.ready}).Count-eq1-and-not$s.window.enabled}
 $surface=@($b.surfaces|Where-Object pid -eq $fixtureData.child.pid)[0]
 $root=$windows[1]
 $null=WaitState 1 {param($s)@([IsolatedViewer]::WindowsOn($viewers[1].Name,$viewers[1].Pid)|Where-Object Owner -eq $root).Count-eq1}
 $windows[1]=([IsolatedViewer]::WindowsOn($viewers[1].Name,$viewers[1].Pid)|Where-Object Owner -eq $root|Select-Object -First 1).Hwnd
 $guest=FixtureState
 ClickFixture $guest.child.edit $guest $surface
 Shortcut 1 0x41 0x1e
 Key 1 0x43 0x2e $true;Key 1 0x43 0x2e $false
 ClickFixture $guest.child.button $guest $surface
 $null=WaitState 1 {param($s)@($s.surfaces|Where-Object{$_.pid-eq$fixtureData.child.pid-and$_.title-like("*commits "+($previousCommits+1))}).Count-eq1}
 $guest=FixtureState
 if($guest.child.integrity-ne12288-or$guest.child.text-cne'c'){throw 'High window input did not verify'}
 Check 'high-window-input-with-other-app-connected' $guest.child
 $null=[IsolatedViewer]::ClickOn($viewers[0].Name,$windows[0],150,160)
 Shortcut 0 0x54 0x14
 $null=WaitState 0 {param($s)$s.window.title-like'New tab*'}
 if((State 1).window.enabled){throw 'Modal ownership was unexpectedly lost'}
 Shortcut 0 0x57 0x11
 $null=WaitState 0 {param($s)$s.viewport_ready-and$s.window.title-notlike'New tab*'}
 Check 'modal-does-not-disable-other-app' @{browser_operable=$true;fixture_parent_disabled=$true}
 $r=[IsolatedViewer]::ClientOn($viewers[1].Name,$windows[1]);$scale=$r.Right/($surface.rect[2]-$surface.rect[0])
 $null=[IsolatedViewer]::ClickOn($viewers[1].Name,$windows[1],($r.Right-23*$surface.dpi/96*$scale),(16*$surface.dpi/96*$scale))
 $windows[1]=$root
 $null=WaitState 1 {param($s)$s.surfaces.Count-eq0-and$s.window.enabled-and$s.viewport_ready}
 # First client exits while the second still accepts a real raw key.
 $null=[IsolatedViewer]::SendOn($viewers[0].Name,$windows[0],0x10,0,0)
 $firstProcess=Get-Process -Id $viewers[0].Pid -ErrorAction SilentlyContinue
 if($firstProcess-and-not$firstProcess.WaitForExit(10000)){throw 'First client did not exit'}
 $b=State 1
 $null=[IsolatedViewer]::ClickOn($viewers[1].Name,$windows[1],80,([int](110*$b.geometry.actual_dpi/96)))
 Shortcut 1 0x41 0x1e
 Key 1 0x42 0x30 $true;Key 1 0x42 0x30 $false
 $null=WaitState 1 {param($s)$s.input_accepted-gt$b.input_accepted-and$s.viewport_ready}
 $file=$fixtureData.root.state_file.Replace("'","''")
 $g="Get-Content -LiteralPath '$file' -Raw"
 $reply=& "$PSScriptRoot/Invoke-LabVmRequest.ps1" -Action guestInvoke -Arguments @{script=$g} -TimeoutSeconds 30
 $actual=$reply.output|ConvertFrom-Json
 if($actual.text-cne'b'){throw ('Raw key did not reach second APP: '+$actual.text)}
 if($watcher.HasExited-or(Test-Path (Join-Path (Split-Path $Record) 'session-restoration.json'))){throw 'First close prematurely restored the session'}
 Check 'first-close-preserves-session-and-input' @{actual=$actual.text;watcher_running=$true}
 $null=[IsolatedViewer]::SendOn($viewers[1].Name,$windows[1],0x10,0,0)
 if(-not$watcher.WaitForExit(60000)){throw 'Final-close restoration deadline'}
 $directory=Split-Path $Record
 if(Test-Path "$directory/restoration-error.json"){throw (Get-Content "$directory/restoration-error.json" -Raw)}
 $cleanup=Get-Content "$directory/app-restoration.json" -Raw|ConvertFrom-Json
 if($cleanup.hosts_stopped-ne2-or$cleanup.held_keys.Count-or@($cleanup.input_helpers|Where-Object pending_releases -ne 0).Count-or@($cleanup.apps|Where-Object verified -eq $false).Count){throw 'Group restoration did not verify'}
 Check 'last-close-restores-all-members' $cleanup
}catch{$failure=$_;$_|Out-String|Set-Content "$Out/error.txt"}finally{
 foreach($v in $viewers){
  $p=Get-Process -Id $v.Pid -ErrorAction SilentlyContinue
  if($p){$h=[IsolatedViewer]::Find($v.Name,$v.Pid);if($h){$null=[IsolatedViewer]::SendOn($v.Name,$h,0x10,0,0)};if(-not$p.WaitForExit(10000)){Stop-Process -Id $p.Id}}
  $v.Dispose()
 }
 if($watcher){if(-not$watcher.WaitForExit(60000)){throw 'Watcher cleanup deadline'}}else{$null=& "$PSScriptRoot/Restore-LabThirdPartySession.ps1" -Record $Record}
}
if($failure){throw $failure}
$checks|Select-Object case,passed
