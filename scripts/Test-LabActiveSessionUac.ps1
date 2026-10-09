#Requires -Version 7.0
param([Parameter(Mandatory)][string]$BinaryDirectory,[Parameter(Mandatory)][string]$Out,[Parameter(Mandatory)][int]$TargetSession,[Parameter(Mandatory)][int]$AppPid,[switch]$Approve)
# Dedicated VM only. Uses its existing administrator channel; no host UAC/input.
$ErrorActionPreference='Stop'
if($env:COMPUTERNAME-cne'ANYREMOTE-LAB'){throw 'Dedicated VM only'}
if((Get-Process -Id $AppPid).SessionId-ne$TargetSession){throw 'APP session identity differs'}
if(Test-Path $Out){throw 'Fresh result directory required'}
$Out=(New-Item -ItemType Directory $Out).FullName
$inbox=(New-Item -ItemType Directory "$Out/inbox").FullName
$workerDirectory=(New-Item -ItemType Directory "$Out/worker").FullName
$acl=Get-Acl $workerDirectory
$acl.AddAccessRule([Security.AccessControl.FileSystemAccessRule]::new((Get-LocalUser AnyRemoteLab).SID,'Modify','ContainerInherit, ObjectInherit','None','Allow'))
Set-Acl $workerDirectory $acl
$targetHash=(Get-FileHash "$BinaryDirectory/anyremote-uac-target.exe").Hash
$watch=[IO.FileSystemWatcher]::new('C:\ProgramData');$watch.IncludeSubdirectories=$true;$watch.EnableRaisingEvents=$true
$localWatch=[IO.FileSystemWatcher]::new($Out);$localWatch.IncludeSubdirectories=$true;$localWatch.EnableRaisingEvents=$true
$bootstrap=$null;$stage=$null;$task=$null;$folder=$null;$report=@{passed=$false;target_session=$TargetSession;action=$(if($Approve){'approve_fixed_probe'}else{'cancel'});app_pid=$AppPid}
function WaitFile([string]$path,[IO.FileSystemWatcher]$watcher,[int]$seconds=45){
 $end=[DateTime]::UtcNow.AddSeconds($seconds)
 while(-not(Test-Path $path)){$left=[int]($end-[DateTime]::UtcNow).TotalMilliseconds;if($left-le0){throw "Timed out: $path"};$null=$watcher.WaitForChanged([IO.WatcherChangeTypes]::All,$left)}
 Get-Content $path -Raw|ConvertFrom-Json
}
try{
 $args='bootstrap --out "'+$inbox+'" --session '+$TargetSession+' --seconds 120 --target-sha256 '+$targetHash
 if($Approve){$args+=' --allow-fixed-probe-approval'}
 $bootstrap=Start-Process "$BinaryDirectory/anyremote-uac.exe" -ArgumentList $args -WindowStyle Hidden -PassThru -RedirectStandardError "$Out/bootstrap.err"
 $end=[DateTime]::UtcNow.AddSeconds(15)
 while(-not$stage){$stage=Get-ChildItem C:\ProgramData -Directory -Filter ('AnyRemoteUacProbe-'+$bootstrap.Id+'-*')|Select-Object -First 1 -ExpandProperty FullName;if($stage){break};if($bootstrap.HasExited){throw 'Bootstrap exited before stage creation'};$left=[int]($end-[DateTime]::UtcNow).TotalMilliseconds;if($left-le0){throw 'No bootstrap stage'};$null=$watch.WaitForChanged([IO.WatcherChangeTypes]::All,$left)}
 $ready=WaitFile "$stage/helper-ready.json" $watch
 if($ready.environment.process_session.id-ne$TargetSession){throw 'Helper session differs'}
 $report.helper=$ready;$report.stage=$stage
 $worker=@'
param([string]$Target,[string]$Result)
$ErrorActionPreference='Stop'
try{$i=[Diagnostics.ProcessStartInfo]::new();$i.FileName=$Target;$i.UseShellExecute=$true;$i.Verb='runas';$p=[Diagnostics.Process]::Start($i);$id=$p.Id;$p.WaitForExit();$r=@{started=$true;pid=$id;exit_code=$p.ExitCode}}
catch{$e=$_.Exception;while($e.InnerException){$e=$e.InnerException};$r=@{started=$false;error=$e.Message;native_error=$e.NativeErrorCode}}
$r|ConvertTo-Json|Set-Content ($Result+'.tmp');[IO.File]::Move($Result+'.tmp',$Result)
'@
 $worker|Set-Content "$Out/target.ps1"
 $schedule=New-Object -ComObject Schedule.Service;$schedule.Connect();$folder=$schedule.GetFolder('\AnyRemoteLab');$definition=$schedule.NewTask(0)
 $definition.Principal.UserId=(Get-LocalUser AnyRemoteLab).SID.Value;$definition.Principal.LogonType=3;$definition.Principal.RunLevel=0
 $definition.Settings.ExecutionTimeLimit='PT3M';$definition.Settings.DisallowStartIfOnBatteries=$false;$definition.Settings.StopIfGoingOnBatteries=$false
 $action=$definition.Actions.Create(0);$action.Path='C:\AnyRemoteLab\pwsh\pwsh.exe';$action.Arguments='-NoProfile -WindowStyle Hidden -File "'+$Out+'\target.ps1" -Target "'+$stage+'\anyremote-uac-target.exe" -Result "'+$Out+'\worker\target.json"'
 $task='SessionUac-'+[guid]::NewGuid().ToString('N');$registered=$folder.RegisterTaskDefinition($task,$definition,0x12,$definition.Principal.UserId,$null,3);$null=$registered.RunEx($null,4,$TargetSession,$null)
 $end=[DateTime]::UtcNow.AddSeconds(55);$prompt=$null
 while(-not$prompt){foreach($f in @(Get-ChildItem $stage -Filter prompt.json -Recurse)){$p=Get-Content $f.FullName -Raw|ConvertFrom-Json;if($p.observation.ready -and $p.expected_consent_pid){$prompt=$p;break}};if($prompt){break};$left=[int]($end-[DateTime]::UtcNow).TotalMilliseconds;if($left-le0){throw 'No ready secure-desktop prompt'};$null=$watch.WaitForChanged([IO.WatcherChangeTypes]::All,$left)}
 $report.prompt=$prompt
 @{action=$(if($Approve){'approve_fixed_probe'}else{'cancel'});expected_pid=$prompt.expected_consent_pid}|ConvertTo-Json|Set-Content "$inbox/command.tmp"
 [IO.File]::Move("$inbox/command.tmp","$inbox/command.json")
 $report.helper_action=WaitFile "$stage/action-00.json" $watch
 if(-not$report.helper_action.response.success){throw 'Secure helper rejected the action'}
 $report.target=WaitFile "$Out/worker/target.json" $localWatch
 if($Approve){$report.elevated_target=WaitFile "$stage/target-result.json" $watch;if(-not$report.target.started -or $report.target.pid-ne$report.elevated_target.environment.process_id -or $report.elevated_target.environment.process_token.elevated-ne$true){throw 'Elevated target execution was not independently confirmed'}}
 elseif($report.target.started -or $report.target.native_error-ne1223){throw 'Cancellation not confirmed by requester'}
 $report.passed=$true
}catch{$report.error=$_.ToString()}
finally{
 if($stage){New-Item -ItemType File "$inbox/stop" -Force|Out-Null
  try{$null=WaitFile "$stage/helper-finished.json" $watch 30
   # Bootstrap removes its executable copies itself; export only durable evidence.
   $null=New-Item -ItemType Directory "$Out/evidence" -Force
   foreach($file in Get-ChildItem $stage -File -Recurse|Where-Object Extension -in '.json','.png'){
    if($file.Name-eq'target-result.json'){continue} # Already in report; bootstrap absorbs/removes it.
    $relative=[IO.Path]::GetRelativePath($stage,$file.FullName);$destination=Join-Path "$Out/evidence" $relative
    $null=New-Item -ItemType Directory (Split-Path $destination) -Force;Copy-Item $file.FullName $destination
   }
   New-Item -ItemType File "$inbox/exported" -Force|Out-Null
  }catch{$report.cleanup_error=$_.ToString()}
 }
 if($bootstrap){$report.bootstrap_exited=$bootstrap.WaitForExit(30000);if($report.bootstrap_exited){$report.bootstrap_exit_code=$bootstrap.ExitCode}}
 if($task){$folder.DeleteTask($task,0)}
 $report.stage_removed=$stage-and-not(Test-Path $stage)
 $report.remaining_services=@(Get-Service 'AnyRemoteUacProbe-*' -ErrorAction SilentlyContinue|Select-Object Name,Status)
 $report|ConvertTo-Json -Depth 40|Set-Content "$Out/result.json"
 $watch.Dispose();$localWatch.Dispose()
}
$report|Select-Object passed,error,cleanup_error,bootstrap_exit_code,stage_removed,target_session,action|ConvertTo-Json
