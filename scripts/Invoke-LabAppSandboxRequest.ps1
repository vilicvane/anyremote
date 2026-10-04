#Requires -Version 7.0
[CmdletBinding()]
param([Parameter(Mandatory)][string]$Action,[hashtable]$Arguments=@{},[int]$TimeoutSeconds=45)
$ErrorActionPreference='Stop'
. "$PSScriptRoot/LabEnvironment.ps1"
$config=Get-LabConfiguration
if($config.backend -ne 'appsandbox'){throw 'App Sandbox lab must be selected explicitly'}
$repo=Split-Path $PSScriptRoot -Parent
$status=Invoke-LabAppSandboxApi "/vms/$($config.name)"
if($Action -eq 'status'){return $status}
if($Action -in @('start','save','stop')){
    throw 'Use the explicit App Sandbox lifecycle API; stop must not imply graceful shutdown'
}
if($Action -notin @('guestInvoke','copyToGuest','copyFromGuest')){throw "Unsupported App Sandbox lab action: $Action"}
$ssh=Invoke-LabAppSandboxApi "/vms/$($config.name)/sshInfo"
if(-not $status.running -or -not $ssh.keyDeployed -or $ssh.sshState -ne 4 -or $ssh.host -ne '127.0.0.1' -or $ssh.user -ne 'AnyRemoteLab'){
    throw 'Authenticated lab SSH endpoint is not ready'
}
function Invoke-LabSshProcess([string]$Executable,[string[]]$ArgumentList) {
    $start=[Diagnostics.ProcessStartInfo]::new($Executable)
    $start.UseShellExecute=$false;$start.CreateNoWindow=$true
    $start.RedirectStandardOutput=$true;$start.RedirectStandardError=$true
    foreach($arg in $ArgumentList){$start.ArgumentList.Add($arg)}
    $process=[Diagnostics.Process]::Start($start)
    $stdout=$process.StandardOutput.ReadToEndAsync();$stderr=$process.StandardError.ReadToEndAsync()
    try {
        if(-not $process.WaitForExit($TimeoutSeconds*1000)){
            $process.Kill($true)
            throw 'SSH deadline expired; guest outcome unknown. Inspect before retrying.'
        }
        $output=$stdout.GetAwaiter().GetResult();$errorText=$stderr.GetAwaiter().GetResult()
        if($process.ExitCode){throw "Lab SSH failed ($($process.ExitCode)): $errorText $output"}
        $output
    }finally{$process.Dispose()}
}
$options=@('-i','C:/ProgramData/AppSandbox/ssh/id_appsandbox','-o','IdentitiesOnly=yes','-o','BatchMode=yes','-o','ConnectTimeout=10',
    '-o','StrictHostKeyChecking=accept-new','-o',('UserKnownHostsFile='+$config.known_hosts),'-o',('HostKeyAlias=appsandbox-'+$config.name))
$peer='AnyRemoteLab@127.0.0.1'
if($Action -eq 'guestInvoke'){
    # Windows OpenSSH / Windows PowerShell can stall while reading a long stdin
    # request. Transfer a bounded, hashed script over SFTP, then execute a short
    # command. Request directories are private on both hosts; no secrets enter
    # command lines, and each side removes its request file in finally.
    $requestId=[Guid]::NewGuid().ToString('N')
    $requestDirectory=Join-Path (Split-Path $config.known_hosts) 'requests'
    Assert-LabNoReparse $requestDirectory
    $newDirectory=-not(Test-Path -LiteralPath $requestDirectory)
    $null=New-Item -ItemType Directory -Force $requestDirectory
    $acl=[Security.AccessControl.DirectorySecurity]::new()
    $acl.SetAccessRuleProtection($true,$false)
    foreach($sid in @([Security.Principal.WindowsIdentity]::GetCurrent().User.Value,'S-1-5-18','S-1-5-32-544')){
        $acl.AddAccessRule([Security.AccessControl.FileSystemAccessRule]::new([Security.Principal.SecurityIdentifier]::new($sid),'FullControl','ContainerInherit,ObjectInherit','None','Allow'))
    }
    if($newDirectory){Set-Acl $requestDirectory $acl}
    $currentAcl=Get-Acl $requestDirectory
    $allowedSids=@([Security.Principal.WindowsIdentity]::GetCurrent().User.Value,'S-1-5-18','S-1-5-32-544')
    if(-not $currentAcl.AreAccessRulesProtected -or @($currentAcl.GetAccessRules($true,$true,[Security.Principal.SecurityIdentifier])|Where-Object {$_.IdentityReference.Value -notin $allowedSids}).Count){
        throw 'Private request directory permissions changed'
    }
    $localRequest=Join-Path $requestDirectory ($requestId+'.ps1')
    $remoteRequest='C:\ProgramData\AnyRemoteLabManagement\'+$requestId+'.ps1'
    $setup=@'
$ErrorActionPreference='Stop'
if($env:COMPUTERNAME -cne 'ANYREMOTE-LAB'){throw 'Dedicated lab only'}
$dir='C:\ProgramData\AnyRemoteLabManagement'
foreach($path in @('C:\ProgramData',$dir)){
 if((Test-Path -LiteralPath $path) -and ((Get-Item -LiteralPath $path -Force).Attributes -band [IO.FileAttributes]::ReparsePoint)){throw 'Guest request path contains a reparse point'}
}
$null=New-Item -ItemType Directory -Force $dir
$acl=[Security.AccessControl.DirectorySecurity]::new()
$acl.SetOwner([Security.Principal.SecurityIdentifier]::new('S-1-5-32-544'))
$acl.SetAccessRuleProtection($true,$false)
foreach($sid in @('S-1-5-18','S-1-5-32-544')){
 $acl.AddAccessRule([Security.AccessControl.FileSystemAccessRule]::new([Security.Principal.SecurityIdentifier]::new($sid),'FullControl','ContainerInherit,ObjectInherit','None','Allow'))
}
Set-Acl $dir $acl
'@
    function Invoke-EncodedGuest([string]$ScriptText){
        $encoded=[Convert]::ToBase64String([Text.Encoding]::Unicode.GetBytes($ScriptText))
        Invoke-LabSshProcess 'C:/Windows/System32/OpenSSH/ssh.exe' ($options+@('-n','-T','-p',[string]$ssh.port,$peer,('powershell.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass -EncodedCommand '+$encoded)))
    }
    try{
        $null=Invoke-EncodedGuest $setup
        [IO.File]::WriteAllText($localRequest,$Arguments.script,[Text.UTF8Encoding]::new($false))
        if((Get-Item $localRequest).Length -gt 3000000){throw 'Management request too large'}
        $hash=(Get-FileHash $localRequest).Hash
        $null=Invoke-LabSshProcess 'C:/Windows/System32/OpenSSH/scp.exe' ($options+@('-P',[string]$ssh.port,$localRequest,($peer+':'+$remoteRequest.Replace('\','/'))))
        $wrapper=@'
$ErrorActionPreference='Stop'
$path='__PATH__'
try {
 if($env:COMPUTERNAME -cne 'ANYREMOTE-LAB'){throw 'Dedicated lab only'}
 if((Get-FileHash $path).Hash -cne '__HASH__'){throw 'Request hash mismatch'}
 $script=[IO.File]::ReadAllText($path,[Text.Encoding]::UTF8)
 $output=(& ([scriptblock]::Create($script))|Out-String)
 $reply=@{ok=$true;output=$output}
}catch{$reply=@{ok=$false;error=$_.ToString();stack=$_.ScriptStackTrace}}
finally{Remove-Item -LiteralPath $path -ErrorAction SilentlyContinue}
[Convert]::ToBase64String([Text.Encoding]::UTF8.GetBytes(($reply|ConvertTo-Json -Depth 20 -Compress)))
'@
        $raw=Invoke-EncodedGuest $wrapper.Replace('__PATH__',$remoteRequest).Replace('__HASH__',$hash)
        $result=[Text.Encoding]::UTF8.GetString([Convert]::FromBase64String($raw.Trim()))|ConvertFrom-Json
        if(-not $result.ok){throw "Guest failed: $($result.error) $($result.stack)"}
        return [pscustomobject]@{output=$result.output}
    }finally{Remove-Item -LiteralPath $localRequest -ErrorAction SilentlyContinue}
}
if($Arguments.hostFile -notmatch '^[A-Za-z0-9][A-Za-z0-9_.-]{0,119}$'){throw 'Invalid transfer leaf'}
if($Arguments.guestPath -notmatch '^C:\\AnyRemoteLab\\[A-Za-z0-9_\\ .-]+$'){throw 'Transfer must stay in the guest lab directory'}
if(@($Arguments.guestPath.Split('\') | Where-Object {$_ -in @('.','..') -or $_ -match '[. ]$'}).Count){throw 'Ambiguous guest path segment'}
$normalizedGuestPath=[IO.Path]::GetFullPath($Arguments.guestPath)
if(-not $normalizedGuestPath.StartsWith('C:\AnyRemoteLab\',[StringComparison]::OrdinalIgnoreCase)){throw 'Guest transfer escapes lab directory'}
$local=Join-Path $repo ('artifacts/lab-vm/exchange/files/'+$Arguments.hostFile)
Assert-LabNoReparse $local
$remote=$peer+':'+$Arguments.guestPath.Replace('\','/')
if($Action -eq 'copyToGuest'){
    $null=Invoke-LabSshProcess 'C:/Windows/System32/OpenSSH/scp.exe' ($options+@('-P',[string]$ssh.port,$local,$remote))
}else{
    if(Test-Path -LiteralPath $local){throw 'Transfer destination already exists'}
    $null=Invoke-LabSshProcess 'C:/Windows/System32/OpenSSH/scp.exe' ($options+@('-P',[string]$ssh.port,$remote,$local))
}
[pscustomobject]@{copied=$true;hostFile=$Arguments.hostFile;guestPath=$Arguments.guestPath}
