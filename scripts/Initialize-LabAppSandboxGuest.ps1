#Requires -Version 5.1
[CmdletBinding()]
param(
    [Parameter(Mandatory)][securestring]$SessionPassword,
    [Parameter(Mandatory)][ValidatePattern('^S-1-5-21-\d+-\d+-\d+-\d+$')][string]$ExpectedUserSid
)
# Run over the authenticated App Sandbox SSH channel, after verified payload
# deployment. This initializes only the dedicated fresh Windows 11 Pro lab.
$ErrorActionPreference='Stop'
$identity=[Security.Principal.WindowsIdentity]::GetCurrent()
$computer=Get-CimInstance Win32_ComputerSystem
$edition=(Get-ItemProperty 'HKLM:\SOFTWARE\Microsoft\Windows NT\CurrentVersion').EditionID
if($env:COMPUTERNAME -cne 'ANYREMOTE-LAB' -or $computer.Model -ne 'Virtual Machine' -or $edition -ne 'Professional'){
    throw 'Dedicated Windows 11 Pro VM only'
}
if(-not [Security.Principal.WindowsPrincipal]::new($identity).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)){
    throw 'Elevated guest SSH token required'
}
$user=Get-LocalUser AnyRemoteLab
if($user.SID.Value -ne $ExpectedUserSid -or $identity.User.Value -ne $ExpectedUserSid){throw 'Guest identity mismatch'}
$root='C:\AnyRemoteLab'
if(Test-Path "$root\appsandbox-initialized.json"){throw 'Guest already initialized'}
foreach($file in @('pwsh\pwsh.exe','bin\VC_redist.x64.exe','remote-idd\AnyRemoteLabIdd.inf','remote-idd.cer','target\debug\anyremote_rds_provider.dll')){
    if(-not(Test-Path -LiteralPath "$root\$file")){throw "Missing payload: $file"}
}
if((Get-Content "$root\remote-idd\AnyRemoteLabIdd.inf" -Raw) -notmatch [regex]::Escape($ExpectedUserSid)){
    throw 'IDD package belongs to another account'
}
$policy=Get-ItemProperty 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System'
if($policy.EnableLUA -ne 1 -or $policy.PromptOnSecureDesktop -ne 1 -or $policy.ConsentPromptBehaviorAdmin -ne 5){
    throw 'Default UAC policy required'
}
# The lab's interactive scheduled tasks run locally staged PowerShell scripts.
try{Set-ExecutionPolicy -Scope LocalMachine -ExecutionPolicy RemoteSigned -Force}catch{
    # A process-level policy reports an override after the machine write.
    if((Get-ExecutionPolicy -Scope LocalMachine) -ne 'RemoteSigned'){throw}
}
if((Get-ExecutionPolicy -Scope LocalMachine) -ne 'RemoteSigned'){throw 'Guest script policy was not applied'}
function Set-ProtectedDirectory([string]$Path,[string]$ExtraSid,[string]$ExtraRights='ReadAndExecute') {
    $null=New-Item -ItemType Directory -Force -Path $Path
    $acl=[Security.AccessControl.DirectorySecurity]::new()
    $acl.SetOwner([Security.Principal.SecurityIdentifier]::new('S-1-5-32-544'))
    $acl.SetAccessRuleProtection($true,$false)
    foreach($sid in @('S-1-5-18','S-1-5-32-544')){
        $acl.AddAccessRule([Security.AccessControl.FileSystemAccessRule]::new([Security.Principal.SecurityIdentifier]::new($sid),'FullControl','ContainerInherit,ObjectInherit','None','Allow'))
    }
    if($ExtraSid){
        $acl.AddAccessRule([Security.AccessControl.FileSystemAccessRule]::new([Security.Principal.SecurityIdentifier]::new($ExtraSid),$ExtraRights,'ContainerInherit,ObjectInherit','None','Allow'))
    }
    Set-Acl -LiteralPath $Path -AclObject $acl
}
Set-ProtectedDirectory $root $ExpectedUserSid
foreach($leaf in @('scripts','artifacts','session-demo-v11')){Set-ProtectedDirectory "$root\$leaf" $ExpectedUserSid Modify}
$redist=Start-Process "$root\bin\VC_redist.x64.exe" -ArgumentList '/install /quiet /norestart' -WindowStyle Hidden -Wait -PassThru
if($redist.ExitCode -notin @(0,1638,3010)){throw "VC runtime install failed: $($redist.ExitCode)"}
foreach($store in @('Root','TrustedPublisher')){
    & certutil.exe -f -addstore $store "$root\remote-idd.cer" | Out-File "$root\artifacts\certificate-$store.txt"
    if($LASTEXITCODE){throw "Lab certificate import failed: $store"}
}
& pnputil.exe /add-driver "$root\remote-idd\AnyRemoteLabIdd.inf" | Out-File "$root\artifacts\idd-install.txt"
if($LASTEXITCODE -notin @(0,3010)){throw 'Remote IDD staging failed'}
# No console IDD device is created; the custom session creates its remote IDD.
$termSid=([Security.Principal.NTAccount]::new('NT SERVICE','TermService')).Translate([Security.Principal.SecurityIdentifier]).Value
$secretRoot='C:\ProgramData\AnyRemoteLabSession'
Set-ProtectedDirectory $secretRoot $termSid
Add-Type -AssemblyName System.Security
$pointer=[Runtime.InteropServices.Marshal]::SecureStringToGlobalAllocUnicode($SessionPassword)
try{
    $bytes=New-Object byte[] ($SessionPassword.Length*2)
    [Runtime.InteropServices.Marshal]::Copy($pointer,$bytes,0,$bytes.Length)
    [IO.File]::WriteAllBytes("$secretRoot\credential.bin",[Security.Cryptography.ProtectedData]::Protect($bytes,$null,[Security.Cryptography.DataProtectionScope]::LocalMachine))
}finally{
    if($bytes){[Array]::Clear($bytes,0,$bytes.Length)}
    [Runtime.InteropServices.Marshal]::ZeroFreeGlobalAllocUnicode($pointer)
}
$logRoot='C:\ProgramData\AnyRemoteLabRemoteIdd'
Set-ProtectedDirectory $logRoot 'S-1-5-19' Modify
$acl=Get-Acl $logRoot
$acl.AddAccessRule([Security.AccessControl.FileSystemAccessRule]::new([Security.Principal.SecurityIdentifier]::new('S-1-5-20'),'Modify','ContainerInherit,ObjectInherit','None','Allow'))
Set-Acl $logRoot $acl
$scheduler=New-Object -ComObject Schedule.Service;$scheduler.Connect()
try{$null=$scheduler.GetFolder('\AnyRemoteLab')}catch{
    $null=$scheduler.GetFolder('\').CreateFolder('AnyRemoteLab',"O:BAG:BAD:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;GRGX;;;$ExpectedUserSid)")
}
$winlogon='HKLM:\SOFTWARE\Microsoft\Windows NT\CurrentVersion\Winlogon'
Set-ItemProperty $winlogon AutoAdminLogon '0'
Set-ItemProperty $winlogon AutoLogonCount 0 -Type DWord
Remove-ItemProperty $winlogon DefaultPassword -ErrorAction SilentlyContinue
foreach($path in @('C:\Windows\Panther\unattend.xml','C:\Windows\Panther\Unattend\unattend.xml')){
    if(Test-Path $path){
        if((Get-Content $path -Raw) -notmatch 'AnyRemoteLab'){throw 'Unexpected unattended file'}
        Remove-Item -LiteralPath $path -Force
    }
}
Start-Service TermService
$result=@{user_sid=$ExpectedUserSid;edition=$edition;uac_unchanged=$true;auto_logon_disabled=$true;remote_idd_staged=$true;utc=[DateTime]::UtcNow.ToString('o')}
$result|ConvertTo-Json|Set-Content "$root\appsandbox-initialized.json"
$result
