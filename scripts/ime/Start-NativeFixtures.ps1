param(
 [Parameter(Mandatory)][string]$Binary,
 [string]$Record=(Join-Path $env:TEMP 'ime-fixtures.json')
)
$ErrorActionPreference='Stop'
if($env:COMPUTERNAME -cne 'ANYREMOTE-LAB'){throw 'Dedicated VM only'}
$records=@()
foreach($name in @('edit','rich')){
 $state=Join-Path $env:TEMP ("ime-fixture-$name-"+[Guid]::NewGuid().ToString('N')+'.json')
 $watch=[IO.FileSystemWatcher]::new($env:TEMP,(Split-Path $state -Leaf));$watch.EnableRaisingEvents=$true
 try{
  $args='--state-file "'+$state+'"'+$(if($name -eq 'rich'){' --rich-edit'}else{''})
  $p=Start-Process -FilePath $Binary -ArgumentList $args -PassThru
  $deadline=[DateTime]::UtcNow.AddSeconds(15)
  while($true){
   if(Test-Path -LiteralPath $state){
    try{$s=Get-Content $state -Raw|ConvertFrom-Json;if($s.main_hwnd -and $s.edit_hwnd){break}}catch{}
   }
   $left=[int]($deadline-[DateTime]::UtcNow).TotalMilliseconds
   if($left -le 0){throw "Fixture readiness deadline; inspect owned PID $($p.Id)"}
   $null=$watch.WaitForChanged([IO.WatcherChangeTypes]::All,$left)
  }
  $records+=@{name=$name;pid=$p.Id;hwnd=$s.main_hwnd;edit=$s.edit_hwnd;state=$state}
 }finally{$watch.Dispose()}
}
$records|ConvertTo-Json|Set-Content -LiteralPath $Record
$records
