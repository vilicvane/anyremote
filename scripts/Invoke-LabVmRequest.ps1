#Requires -Version 7.0
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$Action,
    [hashtable]$Arguments = @{},
    [ValidateRange(1,600)][int]$TimeoutSeconds = 45
)
$ErrorActionPreference = 'Stop'
if($env:ANYREMOTE_LAB_CONFIG){
    & "$PSScriptRoot/Invoke-LabAppSandboxRequest.ps1" -Action $Action -Arguments $Arguments -TimeoutSeconds $TimeoutSeconds
    return
}
$exchange = Join-Path (Split-Path $PSScriptRoot -Parent) 'artifacts\lab-vm\exchange'
if (-not ('AnyRemoteResponseWatcher' -as [type])) {
    Add-Type @'
using System;
using System.IO;
using System.Threading;
using System.Diagnostics;
public sealed class AnyRemoteResponseWatcher : IDisposable {
    readonly FileSystemWatcher watcher;
    readonly AutoResetEvent changed = new AutoResetEvent(false);
    public AnyRemoteResponseWatcher(string directory) {
        watcher = new FileSystemWatcher(directory, "*.json");
        watcher.Created += (_, e) => Signal();
        watcher.Renamed += (_, e) => Signal();
        watcher.Changed += (_, e) => Signal();
        watcher.Error += (_, e) => Signal();
        watcher.EnableRaisingEvents = true;
    }
    void Signal() { try { changed.Set(); } catch (ObjectDisposedException) {} }
    public void Wait(string path, int timeout) {
        var watch = Stopwatch.StartNew();
        while (!File.Exists(path)) {
            int remaining = timeout - (int)watch.ElapsedMilliseconds;
            if (remaining <= 0 || !changed.WaitOne(remaining)) {
                if (!File.Exists(path)) throw new TimeoutException("Outcome unknown; inspect " + path);
            }
        }
    }
    public void Dispose() { watcher.Dispose(); changed.Dispose(); }
}
'@
}
$watcher = [AnyRemoteResponseWatcher]::new((Join-Path $exchange 'outbox'))
try {
    $request = & "$PSScriptRoot\Submit-LabVmRequest.ps1" -Action $Action -ArgumentsJson ($Arguments | ConvertTo-Json -Depth 16 -Compress) -TimeoutSeconds $TimeoutSeconds | ConvertFrom-Json
    $watcher.Wait($request.response_path, ($TimeoutSeconds + 5) * 1000)
    $reply = Get-Content -LiteralPath $request.response_path -Raw | ConvertFrom-Json
    if (-not $reply.ok) { throw "VM action failed; inspect $($request.response_path)" }
    $reply.result
} finally { $watcher.Dispose() }
