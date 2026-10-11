#Requires -Version 7.0
[CmdletBinding()]
param()
$ErrorActionPreference = 'Stop'
$repo = (Resolve-Path "$PSScriptRoot/../..").Path
$request = "$repo/research/scripts/Invoke-LabVmRequest.ps1"
$interactive = "$repo/research/scripts/Invoke-LabInteractiveTask.ps1"
$exchange = "$repo/research/artifacts/lab-vm/exchange/files"
$record = "$repo/artifacts/shell-preview-20261011/fixture.json"
$previous = $env:ANYREMOTE_LAB_CONFIG
$env:ANYREMOTE_LAB_CONFIG = (Resolve-Path "$repo/artifacts/appsandbox-migration/lab-config.json").Path
$id = [Guid]::NewGuid().ToString('N')
$directory = "C:\AnyRemoteLab\shell-preview-fixture\$id"
try {
    $old = if (Test-Path $record) { Get-Content $record -Raw | ConvertFrom-Json } else { $null }
    $prepare = @'
$ErrorActionPreference='Stop'
if($env:COMPUTERNAME-cne'ANYREMOTE-LAB'){throw 'Dedicated VM only'}
$dir='__DIRECTORY__'
if(Test-Path $dir){throw 'Fresh fixture directory required'}
$null=New-Item -ItemType Directory $dir
$acl=Get-Acl $dir
$acl.AddAccessRule([Security.AccessControl.FileSystemAccessRule]::new((Get-LocalUser AnyRemoteLab).SID,'Modify','ContainerInherit,ObjectInherit','None','Allow'))
Set-Acl $dir $acl
'@
    $null = & $request -Action guestInvoke -Arguments @{script=$prepare.Replace('__DIRECTORY__',$directory)}
    $files = @{}
    foreach ($leaf in @('tabs-fixture.exe','tabs-control.exe')) {
        $source = "$repo/experiments/taskbar-tabs/target/release/$leaf"
        $staged = "shell-fixture-$id-$leaf"
        try {
            Copy-Item $source "$exchange/$staged"
            $files[$leaf]=(Get-FileHash $source).Hash
            $null=& $request -Action copyToGuest -Arguments @{hostFile=$staged;guestPath="$directory\$leaf"}
        } finally { Remove-Item -LiteralPath "$exchange/$staged" -ErrorAction SilentlyContinue }
    }
    $config=[Convert]::ToBase64String([Text.Encoding]::UTF8.GetBytes((@{old=$old;hashes=$files}|ConvertTo-Json -Depth 8 -Compress)))
    $launch=@'
$ErrorActionPreference='Stop'
if($env:COMPUTERNAME-cne'ANYREMOTE-LAB'-or[Diagnostics.Process]::GetCurrentProcess().SessionId-ne1){throw 'VM session 1 only'}
$dir='__DIRECTORY__'
$config=[Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('__CONFIG__'))|ConvertFrom-Json
foreach($entry in $config.hashes.PSObject.Properties){if((Get-FileHash (Join-Path $dir $entry.Name)).Hash-cne$entry.Value){throw 'Fixture hash mismatch'}}
if($config.old){
 $old=Get-Process -Id $config.old.pid -ErrorAction SilentlyContinue
 if($old){
  if($old.ProcessName-ne'tabs-fixture'-or$old.SessionId-ne1-or$old.StartTime.ToUniversalTime().Ticks-ne$config.old.start_ticks){throw 'Old fixture identity changed'}
  $null=& "$dir\tabs-control.exe" close $config.old.hwnd
  if($LASTEXITCODE-or-not$old.WaitForExit(5000)){throw 'Old fixture did not close'}
 }
}
$env:ANYREMOTE_TABS_LOG=$dir
$watcher=[IO.FileSystemWatcher]::new($dir,'*.jsonl');$watcher.EnableRaisingEvents=$true
try{
 $p=Start-Process "$dir\tabs-fixture.exe" -PassThru -WindowStyle Hidden
 $receipt=@{pid=$p.Id;start_ticks=$p.StartTime.ToUniversalTime().Ticks;exe="$dir\tabs-fixture.exe";log="$dir\$($p.Id).jsonl";injected=$false}
 $receipt|ConvertTo-Json|Set-Content "$dir\process.json"
 $deadline=[DateTime]::UtcNow.AddSeconds(15)
 function Wait-Log([string]$Kind){
  while($true){
   if(Test-Path $receipt.log){
    $lines=@(Get-Content $receipt.log|ForEach-Object{try{$_|ConvertFrom-Json -ErrorAction Stop}catch{}})
    $found=$lines|Where-Object kind -eq $Kind|Select-Object -Last 1
    if($found){return $found}
   }
   $left=[int]($deadline-[DateTime]::UtcNow).TotalMilliseconds
   if($left-le0-or$p.HasExited){throw "No fixture event $Kind"}
   $null=$watcher.WaitForChanged([IO.WatcherChangeTypes]::All,$left)
  }
 }
 $receipt.hwnd=(Wait-Log window).hwnd
 $null=Wait-Log taskbar_created
 $null=& "$dir\tabs-control.exe" publish $receipt.hwnd
 if($LASTEXITCODE){throw 'Fixture publication failed'}
 $receipt.tabs=(Wait-Log published).tabs
 $receipt|ConvertTo-Json -Depth 5|Set-Content "$dir\process.json"
 $receipt|ConvertTo-Json -Depth 5 -Compress
}finally{$watcher.Dispose()}
'@
    $result=& $interactive -SessionId 1 -TimeoutSeconds 40 -Script $launch.Replace('__DIRECTORY__',$directory).Replace('__CONFIG__',$config)
    $parsed=$result | ConvertFrom-Json
    if (-not $parsed.hwnd -or -not $parsed.pid) { throw 'Fixture did not return an identity' }
    $result | Set-Content -LiteralPath $record
    $result
} finally { $env:ANYREMOTE_LAB_CONFIG=$previous }
