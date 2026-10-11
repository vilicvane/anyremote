param([Parameter(Mandatory)][string]$Out)
$ErrorActionPreference='Stop'
if($env:COMPUTERNAME -cne 'ANYREMOTE-LAB'){throw 'Dedicated VM only'}
if(Test-Path $Out){throw 'Use a fresh evidence directory'}
$null=New-Item -ItemType Directory -Path $Out
$exe=Join-Path $PSScriptRoot 'anyremote-jumplist-probe.exe'
$reader=Join-Path $Out 'independent-jumplist-reader.exe';Copy-Item $exe $reader
$app='AnyRemote.Lab.JumpList.'+[Guid]::NewGuid().ToString('N')
$wrong='AnyRemote.Lab.JumpList.'+[Guid]::NewGuid().ToString('N')
$reports=[Collections.Generic.List[object]]::new()
function Run([string]$Executable,[string]$Command,[string]$AppId){
 $si=[Diagnostics.ProcessStartInfo]::new($Executable);$si.UseShellExecute=$false;$si.CreateNoWindow=$true;$si.RedirectStandardError=$true;$si.RedirectStandardOutput=$true
 foreach($arg in @($Command,$Out,$AppId)){$si.ArgumentList.Add($arg)}
 $p=[Diagnostics.Process]::Start($si);$stderr=$p.StandardError.ReadToEndAsync();$stdout=$p.StandardOutput.ReadToEndAsync()
 if(-not$p.WaitForExit(15000)){throw "Owned WinRT probe timed out: $($p.Id)"}
 $record=@{exe=$Executable;command=$Command;app_id=$AppId;exit=$p.ExitCode;stdout=$stdout.Result;stderr=$stderr.Result}
 $reports.Add($record)
 if($p.ExitCode-ne0){throw $stderr.Result}
}
try {
 Run $exe 'winrt-publish' $app
 Run $reader 'winrt' $app
 Run $reader 'winrt' $wrong
}finally {
 Run $exe 'winrt-clear' $app
 Run $reader 'winrt' $app
 Run $exe 'cleanup' $app
 Run $exe 'cleanup' $wrong
 $reports|ConvertTo-Json -Depth 10|Set-Content (Join-Path $Out 'winrt-cases.json')
}
$reports
