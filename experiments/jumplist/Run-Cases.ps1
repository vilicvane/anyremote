param([Parameter(Mandatory)][string]$Out)
$ErrorActionPreference='Stop'
if($env:COMPUTERNAME -cne 'ANYREMOTE-LAB'){throw 'Dedicated VM only'}
if(Test-Path $Out){throw 'Use a fresh evidence directory'}
$null=New-Item -ItemType Directory -Path $Out
function Run([string[]]$Arguments) {
 $si=[Diagnostics.ProcessStartInfo]::new((Join-Path $PSScriptRoot 'anyremote-jumplist-probe.exe'))
 $si.UseShellExecute=$false;$si.CreateNoWindow=$true;$si.RedirectStandardOutput=$true;$si.RedirectStandardError=$true
 foreach($arg in $Arguments){$si.ArgumentList.Add($arg)}
 $p=[Diagnostics.Process]::Start($si);$stdout=$p.StandardOutput.ReadToEndAsync();$stderr=$p.StandardError.ReadToEndAsync()
 if(-not$p.WaitForExit(15000)){throw 'Owned fixture timed out'}
 if($p.ExitCode-ne0){throw $stderr.Result}
 $stdout.Result.Trim()
}
$cases=@()
foreach($name in @('early','late')) {
 $case=Join-Path $Out $name
 $app='AnyRemote.Lab.JumpList.'+[Guid]::NewGuid().ToString('N')
 $arguments=@('case',$case,$app);if($name-eq'late'){$arguments+='late'}
 $null=Run $arguments
 $null=Run @('export',$case,$app)
 # Only this randomized fixture's file type is registered, and it is removed
 # before returning. There is no change to an existing handler or user choice.
 $suffix=$app.Split('.')[-1]
 $extension=".anyremotejump$suffix";$prog="AnyRemote.Lab.JumpDoc.$suffix"
 $keys=@("HKCU:\Software\Classes\$extension","HKCU:\Software\Classes\$prog")
 foreach($key in $keys){if(Test-Path $key){throw 'Fixture registration already exists'}}
 try {
  New-Item $keys[0] -Force|Out-Null;Set-Item $keys[0] -Value $prog
  New-Item "$($keys[1])\shell\open\command" -Force|Out-Null
  New-ItemProperty $keys[1] -Name AppUserModelID -Value $app -Force|Out-Null
  Set-Item "$($keys[1])\shell\open\command" -Value ('"'+(Join-Path $PSScriptRoot 'anyremote-jumplist-probe.exe')+'" task "'+$case+'" alpha')
  $document="$case\Document$extension";Set-Content $document 'AnyRemote isolated document fixture'
  $null=Run @('recent',$case,$app,$document)
 } finally {
  foreach($key in $keys){if(Test-Path $key){Remove-Item -LiteralPath $key -Recurse -Force}}
 }
 # This process is independently started after the publisher exits, without hooks.
 $null=Run @('query',$case,$app)
 $cases+=@{name=$name;app_id=$app;directory=$case;capture=@(Get-Content "$case/capture.jsonl"|ForEach-Object{$_|ConvertFrom-Json});query=(Get-Content "$case/public-query.json" -Raw|ConvertFrom-Json);snapshot=(Get-Content "$case/snapshot.json" -Raw|ConvertFrom-Json);registry_cleanup_confirmed=(@($keys|Where-Object{Test-Path $_}).Count-eq0)}
}
$cases|ConvertTo-Json -Depth 25|Set-Content (Join-Path $Out 'cases.json')
$cases
