#Requires -Version 7.0
[CmdletBinding()]
param(
    [ValidateRange(100,500)][int]$ContentScalePercent,
    [switch]$ValidationProbe,
    [switch]$SessionOnly,
    [switch]$ControllerLifetime,
    [string]$ClientPath,
    [string]$ProviderPath,
    [ValidatePattern('^[a-zA-Z0-9 .-]+$')][string]$WindowTitle = 'AnyRemote - Remote Session'
)
Set-StrictMode -Version Latest
$ErrorActionPreference='Stop'
. "$PSScriptRoot/LabEnvironment.ps1"
$lab=Get-LabConfiguration
$repo=Split-Path $PSScriptRoot -Parent
$request=Join-Path $PSScriptRoot 'Invoke-LabVmRequest.ps1'
$id=[Guid]::NewGuid().ToString('N').Substring(0,12)
$run='connection-v10-demo-'+[DateTime]::UtcNow.ToString('yyyyMMdd-HHmmss')+'-'+$id
$out=Join-Path $repo "artifacts\session-demo-v11\$run"
$client=Join-Path $repo 'target\iteration8\debug\anyremote-app-client.exe'
if($ClientPath){$client=(Resolve-Path -LiteralPath $ClientPath).Path}
if($ValidationProbe){$client=Join-Path $repo 'target\iteration12\debug\examples\viewport_probe.exe'}
$provider=Join-Path $repo 'target\iteration11\debug\anyremote_rds_provider.dll'
if($lab.PSObject.Properties.Name -contains 'provider_binary'){$provider=$lab.provider_binary}
if($ProviderPath){$provider=(Resolve-Path -LiteralPath $ProviderPath).Path}
$token=$lab.token_file
if($SessionOnly -and $ValidationProbe){throw 'SessionOnly and ValidationProbe are mutually exclusive'}
if($ControllerLifetime -and -not $SessionOnly){throw 'ControllerLifetime is an explicit SessionOnly option'}
$dependencies=if($SessionOnly){@($provider)}else{@($client,$provider,$token)}
foreach($file in $dependencies){if(-not (Test-Path -LiteralPath $file)){throw "Missing lab dependency: $file"}}
if(-not $SessionOnly -and (Get-Process anyremote-app-client -ErrorAction SilentlyContinue)){throw 'Close the existing lab client first'}
$null=New-Item -ItemType Directory -Path $out
$files=@(
    @{source=$provider;leaf="rds-$id.dll";target='anyremote_rds_provider-v10.dll'},
    @{source=(Join-Path $PSScriptRoot 'Invoke-RdsProviderProbe.ps1');leaf="probe-$id.ps1";target='Invoke-RdsProviderProbe-v11.ps1'},
    @{source=(Join-Path $PSScriptRoot 'Invoke-LabConnectionSequence.ps1');leaf="sequence-$id.ps1";target="sequence-$id.ps1"}
)
foreach($file in $files){
    Copy-Item -LiteralPath $file.source -Destination (Join-Path $repo ('artifacts\lab-vm\exchange\files\'+$file.leaf))
    $file.hash=(Get-FileHash -LiteralPath $file.source).Hash
    $null=& $request -Action copyToGuest -Arguments @{hostFile=$file.leaf;guestPath=('C:\AnyRemoteLab\scripts\'+$file.leaf)}
}
$guest=@'
$ErrorActionPreference='Stop'
if($env:COMPUTERNAME -cne 'ANYREMOTE-LAB'){throw 'Dedicated VM only'}
$run='__RUN__'
$root='C:\AnyRemoteLab\scripts'
$files=ConvertFrom-Json '__FILES__'
foreach($f in $files){if((Get-FileHash ($root+'\'+$f.leaf)).Hash -ne $f.hash){throw 'Guest file hash mismatch'}}
$existing=@(Get-CimInstance Win32_Process | Where-Object {$_.Name -eq 'pwsh.exe' -and $_.CommandLine -match '-RunName connection-v10-'})
if($existing.Count){throw 'Another lab session runner is active'}
$fixture=Get-Content C:\AnyRemoteLab\session-demo-v11\fixture.json -Raw -Encoding UTF8|ConvertFrom-Json
$app=Get-Process -Id $fixture.pid
if($app.ProcessName -ne 'anyremote-text-fixture' -or -not $fixture.running){throw 'Fixture is not alive'}
if('__SESSION_ONLY__' -ne 'True'){
    $hostProcess=Get-Process anyremote-app-host
    if($hostProcess.SessionId -ne $app.SessionId){throw 'APP host is in another session'}
}
foreach($f in $files){if($f.leaf -ne $f.target){Copy-Item ($root+'\'+$f.leaf) ($root+'\'+$f.target) -Force}}
Add-Type @"
using System;using System.ComponentModel;using System.Runtime.InteropServices;
public static class SessionReady {
 [StructLayout(LayoutKind.Sequential)] struct SA {public int Length;public IntPtr Descriptor;public int Inherit;}
 [DllImport("advapi32.dll",CharSet=CharSet.Unicode,SetLastError=true)] static extern bool ConvertStringSecurityDescriptorToSecurityDescriptorW(string s,uint r,out IntPtr p,out uint n);
 [DllImport("kernel32.dll",CharSet=CharSet.Unicode,SetLastError=true)] static extern IntPtr CreateEventW(ref SA sa,bool manual,bool initial,string name);
 [DllImport("kernel32.dll")] static extern IntPtr LocalFree(IntPtr p);
 [DllImport("kernel32.dll")] public static extern uint WaitForSingleObject(IntPtr h,uint ms);
 [DllImport("kernel32.dll")] public static extern bool CloseHandle(IntPtr h);
 [DllImport("kernel32.dll")] public static extern uint WTSGetActiveConsoleSessionId();
 public static IntPtr Create() {
  IntPtr p;uint n;if(!ConvertStringSecurityDescriptorToSecurityDescriptorW("D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;GA;;;NS)",1,out p,out n))throw new Win32Exception();
  try{var sa=new SA{Length=Marshal.SizeOf(typeof(SA)),Descriptor=p};var h=CreateEventW(ref sa,true,false,"Global\\AnyRemoteLab-RdsDemoReady-v11");var e=Marshal.GetLastWin32Error();if(h==IntPtr.Zero)throw new Win32Exception(e);if(e==183){CloseHandle(h);throw new Exception("Ready event exists");}return h;}finally{LocalFree(p);}
 }
}
"@
if([SessionReady]::WTSGetActiveConsoleSessionId() -ne $app.SessionId){throw 'Original APP must start in the console session'}
$ready=[SessionReady]::Create()
try{
 $sid=(Get-LocalUser -Name 'AnyRemoteLab').SID.Value
 $service=New-Object -ComObject Schedule.Service;$service.Connect();$folder=$service.GetFolder('\AnyRemoteLab')
 $definition=$service.NewTask(0)
 $definition.Principal.UserId=$sid;$definition.Principal.LogonType=3;$definition.Principal.RunLevel=1
 $definition.Settings.Enabled=$true;$definition.Settings.AllowDemandStart=$true;$definition.Settings.ExecutionTimeLimit=if('__CONTROLLER_LIFETIME__'-eq'True'){'PT0S'}else{'PT70M'}
 $definition.Settings.DisallowStartIfOnBatteries=$false;$definition.Settings.StopIfGoingOnBatteries=$false
 $action=$definition.Actions.Create(0);$action.Path='C:\AnyRemoteLab\pwsh\pwsh.exe';$action.WorkingDirectory='C:\AnyRemoteLab'
 $action.Arguments='-NoProfile -WindowStyle Hidden -File '+$root+'\__SEQUENCE__ -ExpectedDllSha256 __SHA__ -RunName '+$run+' -Authenticate -InteractiveDemo'
 if('__CONTROLLER_LIFETIME__'-eq'True'){$action.Arguments+=' -ControllerLifetime'}
 $task=$folder.RegisterTaskDefinition($run,$definition,0x12,$sid,$null,3)
 # Multiple logons of the same account must not launch the runner in an older
 # disconnected session. Bind it to the APP session already checked above.
 $null=$task.RunEx($null,4,$app.SessionId,$null)
 if([SessionReady]::WaitForSingleObject($ready,30000) -ne 0){throw 'Remote session did not report logon within deadline; inspect owned runner'}
 if([SessionReady]::WTSGetActiveConsoleSessionId() -eq $app.SessionId){throw 'APP session is still on the console'}
 $lifetime=if('__CONTROLLER_LIFETIME__'-eq'True'){
  $value=Get-Content -LiteralPath ('C:\AnyRemoteLab\artifacts\'+$run+'\controller-lifetime.json') -Raw|ConvertFrom-Json
  $owner=Get-Process -Id $value.owner_pid
  try{
   if($value.mode-cne'controller'-or$null-ne$value.expires_utc-or$owner.StartTime.ToUniversalTime().Ticks-ne$value.owner_start_ticks-or$owner.Path-ine'C:\AnyRemoteLab\pwsh\pwsh.exe'-or$owner.SessionId-ne$app.SessionId){throw 'Controller lifetime owner identity differs'}
   if($task.Definition.Settings.ExecutionTimeLimit-ne'PT0S'){throw 'Controller task still has an execution deadline'}
  }finally{$owner.Dispose()}
  $value
 }else{@{mode='bounded';maximum_seconds=3600;expires_not_after_utc=[DateTimeOffset]::UtcNow.AddHours(1).ToString('o');task_execution_limit='PT70M'}}
 @{run=$run;app_pid=$app.Id;app_hwnd=$fixture.main_hwnd;session_id=$app.SessionId;console_session_id=[SessionReady]::WTSGetActiveConsoleSessionId();task=$run;ready=$true;lifetime=$lifetime}|ConvertTo-Json -Depth 8 -Compress
}finally{[void][SessionReady]::CloseHandle($ready)}
'@
$guest=$guest.Replace('__RUN__',$run).Replace('__FILES__',($files|ConvertTo-Json -Depth 5 -Compress).Replace("'","''")).Replace('__SEQUENCE__',$files[2].leaf).Replace('__SHA__',$files[0].hash).Replace('__SESSION_ONLY__',[string][bool]$SessionOnly).Replace('__CONTROLLER_LIFETIME__',[string][bool]$ControllerLifetime)
$launchFile=Join-Path $out 'launch.json'
# Persist the destination before dispatch: a lost response must still be
# restored against the same VM by a later process.
@{run=$run;lab_config=$env:ANYREMOTE_LAB_CONFIG;controller_lifetime=[bool]$ControllerLifetime}|ConvertTo-Json|Set-Content $launchFile
$started=$false
try{
    $started=$true # The guest task can start even if its response is lost.
    $remote=& $request -Action guestInvoke -Arguments @{script=$guest} -TimeoutSeconds 45
    $remoteInfo=$remote.output | ConvertFrom-Json
    if(-not $remoteInfo.ready){throw 'Remote readiness was not verified'}
    if($SessionOnly){
        $record=@{run=$run;out=$out;remote=$remoteInfo;session_only=$true;controller_lifetime=[bool]$ControllerLifetime;provider_sha256=$files[0].hash;lab_config=$env:ANYREMOTE_LAB_CONFIG}
        $record|ConvertTo-Json -Depth 8|Set-Content -LiteralPath $launchFile
        $record|ConvertTo-Json -Depth 8
        return # The caller must stop this run in its finally block.
    }
    $arguments=@('--vm',$lab.vm_id,'--service','b8f17f92-eba9-4ed8-871f-93601ed34276',
        '--token-file',('"'+$token+'"'),'--out',('"'+(Join-Path $out 'client')+'"'),'--seconds','3600',
        '--window-title',('"'+$WindowTitle+'"'))
    $windowStyle='Normal'
    if($ValidationProbe){
        $arguments=@('--vm',$lab.vm_id,'--service','b8f17f92-eba9-4ed8-871f-93601ed34276',
            '--token-file',('"'+$token+'"'),'--out',('"'+(Join-Path $out 'client')+'"'),
            '--pid',[string]$remoteInfo.app_pid,'--hwnd',[string]$remoteInfo.app_hwnd,'--remote-display')
        $windowStyle='Hidden'
    }elseif($PSBoundParameters.ContainsKey('ContentScalePercent')){$arguments+=@('--content-scale-percent',[string]$ContentScalePercent)}
    $p=Start-Process -FilePath $client -WorkingDirectory $repo -ArgumentList $arguments -PassThru -WindowStyle $windowStyle
    $record=@{run=$run;client_pid=$p.Id;client_start_ticks=$p.StartTime.ToUniversalTime().Ticks;out=$out;remote=$remoteInfo;provider_sha256=$files[0].hash;client_sha256=(Get-FileHash $client).Hash;lab_config=$env:ANYREMOTE_LAB_CONFIG}
    $record|ConvertTo-Json -Depth 8|Set-Content -LiteralPath $launchFile
    $watcher=Start-Process -FilePath (Get-Process -Id $PID).Path -WorkingDirectory $repo -ArgumentList @('-NoProfile','-File',('"'+$PSScriptRoot+'\Watch-LabSessionClient.ps1"'),'-LaunchFile',('"'+$launchFile+'"')) -WindowStyle Hidden -PassThru
    $record.watcher_pid=$watcher.Id
    @{pid=$watcher.Id}|ConvertTo-Json|Set-Content -LiteralPath (Join-Path $out 'watcher.json')
    $record|ConvertTo-Json -Depth 8
}catch{
    $failure=$_
    if($started){try{& "$PSScriptRoot\Stop-LabSessionClient.ps1" -RunName $run|Set-Content (Join-Path $out 'startup-restoration.json')}catch{$_|Out-String|Set-Content (Join-Path $out 'startup-restoration-error.txt')}}
    throw $failure
}
