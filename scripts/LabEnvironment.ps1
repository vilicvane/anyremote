# Explicit process-scoped selection keeps existing demos and their watchers on
# the original VM while a second lab is provisioned.
function Get-LabConfiguration {
    $repo=Split-Path $PSScriptRoot -Parent
    if($env:ANYREMOTE_LAB_CONFIG){
        $config=Get-Content -LiteralPath $env:ANYREMOTE_LAB_CONFIG -Raw|ConvertFrom-Json
        if($config.backend -cne 'appsandbox' -or $config.name -cne 'ANYREMOTE-LAB'){
            throw 'Unsupported lab configuration'
        }
        $vmId=[Guid]::Empty
        if(-not [Guid]::TryParse([string]$config.vm_id,[ref]$vmId) -or $vmId -eq [Guid]::Empty){throw 'Invalid lab VM ID'}
        return $config
    }
    [pscustomobject]@{
        backend='hyperv';name='AnyRemote-Win11Pro-Lab'
        vm_id='027e6e7d-f556-4fe7-8f75-f117f18c4428'
        token_file=(Join-Path $repo 'artifacts/app-demo-20261001-01/session-token.txt')
    }
}
function Assert-LabNoReparse([string]$Path) {
    $item=[IO.FileInfo]::new([IO.Path]::GetFullPath($Path))
    if(-not $item.Exists){$item=[IO.DirectoryInfo]::new($item.FullName)}
    while($null -ne $item){
        if($item.Exists -and ($item.Attributes -band [IO.FileAttributes]::ReparsePoint)){throw 'Lab path contains a reparse point'}
        $item=if($item -is [IO.FileInfo]){$item.Directory}else{$item.Parent}
    }
}
function Use-LabRecord($Record) {
    if($Record.PSObject.Properties.Name -contains 'lab_config' -and $Record.lab_config){
        $env:ANYREMOTE_LAB_CONFIG=[string]$Record.lab_config
    }else{Remove-Item Env:ANYREMOTE_LAB_CONFIG -ErrorAction SilentlyContinue}
}
function Invoke-LabAppSandboxApi {
    param([string]$Path,[string]$Method='Get',$Body)
    $discovery=Get-Content -LiteralPath 'C:/ProgramData/AppSandbox/host.json' -Raw|ConvertFrom-Json
    $uri=[uri]$discovery.endpoint
    if($uri.Scheme -ne 'http' -or $uri.Host -ne '127.0.0.1'){throw 'Expected local App Sandbox daemon'}
    $params=@{Uri=($discovery.endpoint+'/v1'+$Path);Method=$Method;Headers=@{Authorization='Bearer '+$discovery.token};TimeoutSec=60}
    if($Method -ne 'Get'){$params.ContentType='application/json';$params.Body=if($null -eq $Body){'{}'}else{$Body|ConvertTo-Json -Depth 12 -Compress}}
    Invoke-RestMethod @params
}
