#Requires -Version 7.0
[CmdletBinding()]
param([Parameter(Mandatory)][ValidatePattern('^connection-v10-[a-z0-9-]+$')][string]$RunName)
$ErrorActionPreference = 'Stop'
. "$PSScriptRoot/LabEnvironment.ps1"
$launch=Join-Path (Split-Path $PSScriptRoot) "artifacts/session-demo-v11/$RunName/launch.json"
if(Test-Path -LiteralPath $launch){Use-LabRecord (Get-Content -LiteralPath $launch -Raw|ConvertFrom-Json)}
$guest = @'
$ErrorActionPreference='Stop'
if($env:COMPUTERNAME -cne 'ANYREMOTE-LAB'){throw 'Dedicated VM only'}
$run='__RUN__'
$result="C:\AnyRemoteLab\artifacts\$run-wrapper.json"
if(Test-Path $result){Get-Content $result -Raw;return}
$runners=@(Get-CimInstance Win32_Process | Where-Object {$_.Name -eq 'pwsh.exe' -and $_.CommandLine -match ('-RunName '+[regex]::Escape($run)+'(?:\s|$)')})
if($runners.Count -ne 1){throw 'Expected the owned session runner'}
$process=Get-Process -Id $runners[0].ProcessId
Add-Type @"
using System;using System.Runtime.InteropServices;
public static class SessionStop {
 [DllImport("kernel32.dll",CharSet=CharSet.Unicode,SetLastError=true)] public static extern IntPtr OpenEventW(uint access,bool inherit,string name);
 [DllImport("kernel32.dll",SetLastError=true)] public static extern bool SetEvent(IntPtr handle);
 [DllImport("kernel32.dll")] public static extern bool CloseHandle(IntPtr handle);
}
"@
$event=[SessionStop]::OpenEventW(2,$false,'Global\AnyRemoteLab-RdsDemoStop-v11')
if($event -eq [IntPtr]::Zero){throw 'Owned session stop event is unavailable'}
try {if(-not [SessionStop]::SetEvent($event)){throw 'Stop signal failed'}} finally {[void][SessionStop]::CloseHandle($event)}
if(-not $process.WaitForExit(35000)){throw 'Restoration still running; inspect before retrying'}
if(-not (Test-Path $result)){throw 'Runner exited without restoration result'}
Get-Content $result -Raw
'@
$result = & "$PSScriptRoot\Invoke-LabVmRequest.ps1" -Action guestInvoke -Arguments @{script=$guest.Replace('__RUN__',$RunName)} -TimeoutSeconds 45
$result.output
