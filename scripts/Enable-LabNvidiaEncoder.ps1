#Requires -Version 5.1
[CmdletBinding()]
param([Parameter(Mandatory)][string]$DriverDll)
# GPU-PV copies the host driver files but may omit Media Foundation COM
# registration. Run only inside the dedicated VM, after provisioning its GPU.
$ErrorActionPreference='Stop'
$computer=Get-CimInstance Win32_ComputerSystem
if($env:COMPUTERNAME -cne 'ANYREMOTE-LAB' -or $computer.Model -ne 'Virtual Machine'){
    throw 'Dedicated lab VM only'
}
$identity=[Security.Principal.WindowsIdentity]::GetCurrent()
if(-not [Security.Principal.WindowsPrincipal]::new($identity).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)){
    throw 'Elevated guest token required'
}
$path=[IO.Path]::GetFullPath($DriverDll)
$root=Join-Path $env:windir 'System32\HostDriverStore\FileRepository\'
if(-not $path.StartsWith($root,[StringComparison]::OrdinalIgnoreCase) -or [IO.Path]::GetFileName($path) -cne 'nvEncMFTH264x.dll'){
    throw 'Expected the NVIDIA H.264 MFT from the guest HostDriverStore'
}
$item=Get-Item -LiteralPath $path
while($null -ne $item){
    if($item.Attributes -band [IO.FileAttributes]::ReparsePoint){throw 'Driver path contains a reparse point'}
    $item=if($item -is [IO.FileInfo]){$item.Directory}else{$item.Parent}
}
$signature=Get-AuthenticodeSignature -LiteralPath $path
if($signature.Status -ne 'Valid' -or $signature.SignerCertificate.Subject -notmatch '(?:^|, )O=NVIDIA Corporation(?:,|$)'){
    throw 'Expected a valid NVIDIA signature'
}
$gpu=@(Get-CimInstance Win32_VideoController | Where-Object {$_.Name -match 'NVIDIA' -and $_.ConfigManagerErrorCode -eq 0})
if($gpu.Count -ne 1){throw 'Expected one working NVIDIA GPU partition'}
$process=Start-Process (Join-Path $env:windir 'System32\regsvr32.exe') -ArgumentList @('/s',('"'+$path+'"')) -WindowStyle Hidden -Wait -PassThru
if($process.ExitCode){throw "Encoder registration failed: $($process.ExitCode)"}
$key='Registry::HKEY_LOCAL_MACHINE\SOFTWARE\Classes\CLSID\{60F44560-5A20-4857-BFEF-D29773CB8040}\InprocServer32'
if((Get-Item -LiteralPath $key).GetValue('') -ine $path){throw 'Encoder COM registration points to another DLL'}
[pscustomobject]@{registered=$true;driver_dll=$path;sha256=(Get-FileHash -LiteralPath $path).Hash;gpu=$gpu[0].Name;driver_version=$gpu[0].DriverVersion;encode_probe_required=$true}
