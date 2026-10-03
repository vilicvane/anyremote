#Requires -Version 7.0
param(
 [Parameter(Mandatory)][string]$Out,
 [string]$Binary=(Join-Path (Split-Path $PSScriptRoot -Parent) 'target\release\anyremote-app-client.exe'),
 [string]$Title='AnyRemote - Edge Browser'
)
$ErrorActionPreference='Stop'
$repo=Split-Path $PSScriptRoot -Parent
$exe=(Resolve-Path -LiteralPath $Binary).Path
if(Test-Path -LiteralPath $Out){throw 'Use a fresh client output directory'}
$null=New-Item -ItemType Directory -Path $Out
$output=(Resolve-Path -LiteralPath $Out).Path
$token=Join-Path $repo 'artifacts\app-demo-20261001-01\session-token.txt'
if(-not(Test-Path -LiteralPath $token)){throw 'Lab token file missing'}
. "$PSScriptRoot/LabClientLauncher.ps1"
$arguments=@('--vm','027e6e7d-f556-4fe7-8f75-f117f18c4428','--service','b8f17f92-eba9-4ed8-871f-93601ed34276','--token-file',$token,'--out',$output,'--window-title',$Title)
$clientPid=[LabClientLauncher]::Start($exe,$arguments,$repo)
$record=@{pid=$clientPid;out=$output;binary=$exe;sha256=(Get-FileHash $exe).Hash;title=$Title}
$record|ConvertTo-Json|Set-Content (Join-Path $output 'launch.json')
$record
