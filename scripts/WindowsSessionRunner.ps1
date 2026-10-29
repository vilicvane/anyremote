#Requires -Version 7.2
# Shared implementation for the explicit privileged session wrappers.
. "$PSScriptRoot/WindowsSessionInstallation.ps1"

function Get-SessionRunnerNativeSource {
    return @'
using System;
using System.Collections.Generic;
using System.ComponentModel;
using System.IO;
using System.Runtime.InteropServices;
using System.Security.AccessControl;
using System.Security.Cryptography;
using System.Text;
using System.Threading;
using System.Threading.Tasks;
using Microsoft.Win32.SafeHandles;
public sealed class AnyRemoteSessionWatcher : IDisposable {
    static readonly Dictionary<string, AnyRemoteSessionWatcher> active = new Dictionary<string, AnyRemoteSessionWatcher>(StringComparer.OrdinalIgnoreCase);
    readonly string directory;
    readonly AnyRemoteSessionSignal changed;
    readonly SafeWaitHandle consumer;
    bool disposed;
    public AnyRemoteSessionWatcher(string directory) {
        this.directory = Path.TrimEndingDirectorySeparator(Path.GetFullPath(directory));
        string name = "Global\\AnyRemote-Session-Runner-" + Convert.ToHexString(
            SHA256.HashData(Encoding.UTF8.GetBytes(this.directory.ToUpperInvariant())));
        consumer = AnyRemoteSessionSignal.Create(name + "-consumer", true);
        try {
            AnyRemoteSessionSignal.ClaimConsumer(consumer);
            try {
                changed = new AnyRemoteSessionSignal(name);
                lock (active) active.Add(this.directory, this);
            } catch {
                changed?.Dispose();
                AnyRemoteSessionSignal.Release(consumer);
                throw;
            }
        } catch { consumer.Dispose(); throw; }
    }
    public static string ForDirectory(string directory) {
        string current = Path.TrimEndingDirectorySeparator(Path.GetFullPath(directory));
        lock (active) {
            while (current != null) {
                if (active.TryGetValue(current, out var watcher)) return watcher.changed.Name;
                current = Path.GetDirectoryName(current);
            }
        }
        throw new InvalidOperationException("Create the run's watcher before starting a runner task.");
    }
    public void Wait(int milliseconds) { changed.Wait(milliseconds); }
    public void Dispose() {
        if (disposed) return;
        disposed = true;
        lock (active) active.Remove(directory);
        changed.Dispose();
        try { AnyRemoteSessionSignal.Release(consumer); } finally { consumer.Dispose(); }
    }
}
public sealed class AnyRemoteSessionSignal : IDisposable {
    [StructLayout(LayoutKind.Sequential)] struct SecurityAttributes { public int Length; public IntPtr Descriptor; public int Inherit; }
    [DllImport("advapi32.dll", CharSet=CharSet.Unicode, SetLastError=true)] static extern bool ConvertStringSecurityDescriptorToSecurityDescriptorW(string sddl, uint revision, out IntPtr descriptor, out uint length);
    [DllImport("advapi32.dll", SetLastError=true)] static extern bool GetKernelObjectSecurity(SafeWaitHandle handle, uint information, byte[] descriptor, uint length, out uint needed);
    [DllImport("kernel32.dll")] static extern IntPtr LocalFree(IntPtr memory);
    [DllImport("kernel32.dll", CharSet=CharSet.Unicode, SetLastError=true)] static extern SafeWaitHandle CreateEventExW(ref SecurityAttributes attributes, string name, uint flags, uint access);
    [DllImport("kernel32.dll", CharSet=CharSet.Unicode, SetLastError=true)] static extern SafeWaitHandle CreateMutexExW(ref SecurityAttributes attributes, string name, uint flags, uint access);
    [DllImport("kernel32.dll", CharSet=CharSet.Unicode, SetLastError=true)] static extern SafeWaitHandle OpenEventW(uint access, bool inherit, string name);
    [DllImport("kernel32.dll", SetLastError=true)] static extern bool SetEvent(SafeWaitHandle handle);
    [DllImport("kernel32.dll", SetLastError=true)] static extern uint WaitForSingleObject(SafeWaitHandle handle, uint milliseconds);
    [DllImport("kernel32.dll", SetLastError=true)] static extern bool ReleaseMutex(SafeWaitHandle handle);
    readonly SafeWaitHandle handle;
    public string Name { get; }
    internal AnyRemoteSessionSignal(string name) { Name = name; handle = Create(name, false); }
    AnyRemoteSessionSignal(string name, SafeWaitHandle handle) { Name = name; this.handle = handle; }
    internal static SafeWaitHandle Create(string name, bool mutex) {
        IntPtr descriptor;
        if (!ConvertStringSecurityDescriptorToSecurityDescriptorW("O:BAG:BAD:P(A;;GA;;;SY)(A;;GA;;;BA)", 1, out descriptor, out _)) throw new Win32Exception();
        try {
            var attributes = new SecurityAttributes { Length = Marshal.SizeOf<SecurityAttributes>(), Descriptor = descriptor };
            var handle = mutex ? CreateMutexExW(ref attributes, name, 0, 0x120001)
                : CreateEventExW(ref attributes, name, 0, 0x120002);
            if (handle.IsInvalid) { int error = Marshal.GetLastWin32Error(); handle.Dispose(); throw new Win32Exception(error); }
            try { Validate(handle); return handle; } catch { handle.Dispose(); throw; }
        } finally { LocalFree(descriptor); }
    }
    public static AnyRemoteSessionSignal Open(string name) {
        // The producer can signal but cannot consume the consumer's notification.
        var handle = OpenEventW(0x20002, false, name);
        if (handle.IsInvalid) { int error = Marshal.GetLastWin32Error(); handle.Dispose(); throw new Win32Exception(error); }
        try { Validate(handle); return new AnyRemoteSessionSignal(name, handle); } catch { handle.Dispose(); throw; }
    }
    static void Validate(SafeWaitHandle handle) {
        GetKernelObjectSecurity(handle, 5, null, 0, out uint needed);
        if (needed == 0 || needed > 65536) throw new Win32Exception(Marshal.GetLastWin32Error());
        byte[] bytes = new byte[needed];
        if (!GetKernelObjectSecurity(handle, 5, bytes, needed, out _)) throw new Win32Exception();
        ValidateDescriptor(bytes);
    }
    public static void ValidateDescriptor(byte[] bytes) {
        var descriptor = new RawSecurityDescriptor(bytes, 0);
        if (descriptor.Owner == null || !Trusted(descriptor.Owner.Value) || descriptor.DiscretionaryAcl == null ||
            (descriptor.ControlFlags & ControlFlags.DiscretionaryAclProtected) == 0)
            throw new InvalidOperationException("Runner notification must have a protected trusted owner and DACL.");
        foreach (GenericAce entry in descriptor.DiscretionaryAcl) {
            if (!(entry is CommonAce ace) || ace.AceQualifier != AceQualifier.AccessAllowed || !Trusted(ace.SecurityIdentifier.Value))
                throw new InvalidOperationException("Runner notification grants access outside SYSTEM/Administrators.");
        }
    }
    static bool Trusted(string sid) { return sid == "S-1-5-18" || sid == "S-1-5-32-544"; }
    internal static uint Wait(SafeWaitHandle handle, int milliseconds) {
        uint result = WaitForSingleObject(handle, checked((uint)milliseconds));
        if (result == uint.MaxValue) throw new Win32Exception();
        return result;
    }
    internal static void ClaimConsumer(SafeWaitHandle handle) {
        uint result = Wait(handle, 0);
        if (result != 0 && result != 0x80) throw new InvalidOperationException("Another wrapper is consuming this run's events.");
    }
    internal static void Release(SafeWaitHandle handle) { if (!ReleaseMutex(handle)) throw new Win32Exception(); }
    public void Wait(int milliseconds) { Wait(handle, milliseconds); }
    public void Set() { if (!SetEvent(handle)) throw new Win32Exception(); }
    public void Dispose() { handle.Dispose(); }
}
public static class AnyRemoteSessionOutput {
    public static async Task CopyAsync(Stream source, Stream destination, Action notify) {
        byte[] buffer = new byte[81920];
        while (true) {
            int count = await source.ReadAsync(buffer, 0, buffer.Length).ConfigureAwait(false);
            if (count == 0) return;
            await destination.WriteAsync(buffer, 0, count).ConfigureAwait(false);
            // Completed writes are readable with the unbuffered FileStream. File
            // size/last-write notifications can be delayed until a handle closes.
            notify();
        }
    }
    public static async Task DrainAsync(Task exited, Task output, Task errors) {
        var pending = new List<Task> { exited, output, errors };
        while (pending.Count != 0) {
            var completed = await Task.WhenAny(pending).ConfigureAwait(false);
            await completed.ConfigureAwait(false);
            pending.Remove(completed);
        }
    }
    public static void PublishExit(string path, string json, Action notify) {
        try {
            File.WriteAllText(path + ".new", json, new UTF8Encoding(false));
            File.Move(path + ".new", path);
        } finally { notify(); }
    }
}
public static class AnyRemoteSessionRunner {
    [StructLayout(LayoutKind.Sequential)] struct Session { public uint Id; public IntPtr Name; public uint State; }
    [DllImport("wtsapi32.dll", SetLastError=true)] static extern bool WTSEnumerateSessionsW(IntPtr server,uint reserved,uint version,out IntPtr sessions,out uint count);
    [DllImport("wtsapi32.dll", SetLastError=true)] static extern bool WTSQuerySessionInformationW(IntPtr server,uint id,uint field,out IntPtr buffer,out uint bytes);
    [DllImport("wtsapi32.dll")] static extern void WTSFreeMemory(IntPtr memory);
    public static uint[] LoggedOnSessions() {
        IntPtr sessions; uint count;
        if(!WTSEnumerateSessionsW(IntPtr.Zero,0,1,out sessions,out count)) throw new Win32Exception();
        var result=new List<uint>();
        try {
            for(uint i=0;i<count;i++) {
                var session=Marshal.PtrToStructure<Session>(IntPtr.Add(sessions,checked((int)i*Marshal.SizeOf<Session>())));
                IntPtr user; uint bytes;
                if(!WTSQuerySessionInformationW(IntPtr.Zero,session.Id,5,out user,out bytes)) throw new Win32Exception();
                try { if(!String.IsNullOrEmpty(Marshal.PtrToStringUni(user))) result.Add(session.Id); }
                finally { WTSFreeMemory(user); }
            }
        } finally { WTSFreeMemory(sessions); }
        return result.ToArray();
    }
}
'@
}

function Initialize-SessionRunnerNative {
    if ('AnyRemoteSessionRunner' -as [type]) { return }
    Add-Type -TypeDefinition (Get-SessionRunnerNativeSource)
}

function New-SessionRunnerDirectory([string]$Path) {
    $path = Get-SessionInstallerPath $Path
    if (Test-Path -LiteralPath $path) { throw "Use a new control directory: $path" }
    Assert-SessionInstallerProtected (Split-Path $path -Parent)
    $null = New-Item -ItemType Directory -Path $path
    $acl = [Security.AccessControl.DirectorySecurity]::new()
    $acl.SetSecurityDescriptorSddlForm('O:BAG:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)')
    Set-Acl -LiteralPath $path -AclObject $acl
    return $path
}

function Start-SessionRunnerService([string]$Name) {
    $service = Get-Service $Name
    if ($service.Status -eq 'StopPending') { $service.WaitForStatus('Stopped', [TimeSpan]::FromSeconds(30)) }
    $service.Refresh()
    if ($service.Status -eq 'Stopped') {
        try { $service.Start() } catch {
            # A service trigger may race this request. Confirm its real state;
            # do not treat another successful start as a startup failure.
            $service.Refresh()
            if ($service.Status -notin @('Running', 'StartPending')) { throw }
        }
    }
    $service.WaitForStatus('Running', [TimeSpan]::FromSeconds(30))
}

function Get-SessionRunnerStopOutcome([string]$Status, [uint32]$CurrentProcessId,
    [uint32]$OriginalProcessId, [bool]$OriginalExited) {
    if ($Status -eq 'Stopped') { return 'stopped' }
    if ($OriginalExited -and $Status -eq 'Running' -and $CurrentProcessId -ne 0 -and
        $CurrentProcessId -ne $OriginalProcessId) { return 'restarted' }
    return $null
}

function Stop-SessionRunnerService([string]$Name) {
    $service = Get-Service $Name
    $before = Get-CimInstance Win32_Service -Filter "Name='$Name'"
    if ($before.State -ne 'Running' -or $before.ProcessId -eq 0) {
        throw "Expected a running service instance before reload: $Name"
    }
    # Materialize and retain the process handle before Stop. A later PID change
    # alone cannot prove that the service instance we authorized has exited.
    $original = [Diagnostics.Process]::GetProcessById($before.ProcessId)
    try {
        $null = $original.Handle
        $created = $original.StartTime.ToUniversalTime().ToFileTimeUtc()
        $checked = Get-CimInstance Win32_Service -Filter "Name='$Name'"
        if ($original.HasExited -or $checked.ProcessId -ne $before.ProcessId -or $checked.State -ne 'Running') {
            throw "Service instance changed before reload: $Name"
        }
        $service.Stop()
        $stoppedObserved = $false
        try { $service.WaitForStatus('Stopped', [TimeSpan]::FromSeconds(30)); $stoppedObserved = $true }
        catch [System.ServiceProcess.TimeoutException] {
            # A trigger can restart the service between the status samples used
            # by WaitForStatus. Preserve its timeout unless the retained process
            # handle proves exit and SCM confirms a new running instance.
            $after = Get-CimInstance Win32_Service -Filter "Name='$Name'"
            $outcome = Get-SessionRunnerStopOutcome $after.State $after.ProcessId $before.ProcessId $original.HasExited
            if (!$outcome) { throw }
        }
        $after = Get-CimInstance Win32_Service -Filter "Name='$Name'"
        $outcome = if ($stoppedObserved) { 'stopped' } else {
            Get-SessionRunnerStopOutcome $after.State $after.ProcessId $before.ProcessId $original.HasExited
        }
        if (!$outcome) { throw "Service reload boundary is unconfirmed: $Name ($($after.State))" }
        return [ordered]@{ name = $Name; outcome = $outcome; original_pid = $before.ProcessId;
            original_created_100ns = $created; original_exited = $original.HasExited;
            current_pid = $after.ProcessId; current_state = $after.State }
    } finally { $original.Dispose(); $service.Dispose() }
}

function Start-SessionRunnerTask([string]$Directory, [string]$Executable, [string[]]$Arguments) {
    $executable = Get-SessionInstallerPath $Executable
    Assert-SessionInstallerProtected $executable
    $shell = Join-Path $PSHOME 'pwsh.exe'
    if (!(Test-Path -LiteralPath $shell -PathType Leaf)) { throw 'Run this wrapper from PowerShell 7.2 or later on Windows.' }
    $request = [ordered]@{
        executable = $executable; arguments = $Arguments
        stdout = Join-Path $Directory 'stdout.jsonl'; stderr = Join-Path $Directory 'stderr.log'
        exit = Join-Path $Directory 'exit.json'
        wake = [AnyRemoteSessionWatcher]::ForDirectory($Directory)
    }
    $requestPath = Join-Path $Directory 'request.json'
    New-SessionInstallRecord $requestPath $request
    $launcherPath = Join-Path $Directory 'run.ps1'
    # Arguments are data in a protected JSON file, never interpolated into code.
    $launcher = @'
$ErrorActionPreference = 'Stop'
$request = Get-Content -LiteralPath (Join-Path $PSScriptRoot 'request.json') -Raw | ConvertFrom-Json
$result = @{ utc = $null; exit_code = $null; error = $null }
$signal = $null
$process = $null
$output = $null
$errors = $null
try {
    $signal = [AnyRemoteSessionSignal]::Open($request.wake)
    $notify = [Action]::CreateDelegate([Action], $signal, 'Set')
    $output = [IO.FileStream]::new($request.stdout, 'CreateNew', 'Write', 'ReadWrite', 1, 'WriteThrough')
    $errors = [IO.FileStream]::new($request.stderr, 'CreateNew', 'Write', 'ReadWrite', 1, 'WriteThrough')
    $info = [Diagnostics.ProcessStartInfo]::new($request.executable)
    $info.UseShellExecute = $false
    $info.CreateNoWindow = $true
    $info.RedirectStandardOutput = $true
    $info.RedirectStandardError = $true
    foreach ($argument in $request.arguments) { $info.ArgumentList.Add([string]$argument) }
    $process = [Diagnostics.Process]::Start($info)
    $outTask = [AnyRemoteSessionOutput]::CopyAsync($process.StandardOutput.BaseStream, $output, $notify)
    $errTask = [AnyRemoteSessionOutput]::CopyAsync($process.StandardError.BaseStream, $errors, $notify)
    [AnyRemoteSessionOutput]::DrainAsync($process.WaitForExitAsync(), $outTask, $errTask).GetAwaiter().GetResult()
    $result.exit_code = $process.ExitCode
} catch { $result.error = $_.Exception.Message }
finally {
    if ($output) { $output.Dispose() }
    if ($errors) { $errors.Dispose() }
    if ($process) { $process.Dispose() }
    try {
        $result.utc = [DateTime]::UtcNow.ToString('o')
        if ($signal) {
            [AnyRemoteSessionOutput]::PublishExit($request.exit, ($result | ConvertTo-Json), $notify)
        } else {
            [IO.File]::WriteAllText(($request.exit + '.new'), ($result | ConvertTo-Json), [Text.UTF8Encoding]::new($false))
            [IO.File]::Move(($request.exit + '.new'), $request.exit)
        }
    } finally {
        if ($signal) { $signal.Dispose() }
    }
}
if ($null -ne $result.error) { exit 1 }
exit $result.exit_code
'@
    $launcher = "Add-Type -TypeDefinition @'`n" + (Get-SessionRunnerNativeSource) + "`n'@`n" + $launcher
    [IO.File]::WriteAllText($launcherPath, $launcher, [Text.UTF8Encoding]::new($false))
    $taskName = 'AnyRemote-Session-' + [Guid]::NewGuid().ToString('N')
    $action = New-ScheduledTaskAction -Execute $shell -Argument ('-NoLogo -NoProfile -NonInteractive -WindowStyle Hidden -File "' + $launcherPath + '"')
    $principal = New-ScheduledTaskPrincipal -UserId 'SYSTEM' -LogonType ServiceAccount -RunLevel Highest
    $settings = New-ScheduledTaskSettingsSet -ExecutionTimeLimit ([TimeSpan]::Zero) -MultipleInstances IgnoreNew
    $null = Register-ScheduledTask -TaskName $taskName -Action $action -Principal $principal -Settings $settings
    $record = [ordered]@{ task = $taskName; directory = $Directory; executable = $executable;
        stdout = $request.stdout; stderr = $request.stderr; exit = $request.exit; wake = $request.wake }
    New-SessionInstallRecord (Join-Path $Directory 'task.json') $record
    Start-ScheduledTask -TaskName $taskName
    return $record
}

function Read-SessionRunnerEvents([string]$Path) {
    if (!(Test-Path -LiteralPath $Path)) { return }
    $file = [IO.File]::Open($Path, 'Open', 'Read', 'ReadWrite')
    try {
        if ($file.Length -gt 4MB) { throw 'Coordinator output exceeded the startup evidence bound.' }
        $reader = [IO.StreamReader]::new($file, [Text.Encoding]::UTF8)
        try { $text = $reader.ReadToEnd() } finally { $reader.Dispose() }
        $last = $text.LastIndexOf("`n")
        if ($last -ge 0) {
            foreach ($line in $text.Substring(0, $last).Split("`n")) {
                if ($line.Trim()) { $line | ConvertFrom-Json }
            }
        }
    } finally { $file.Dispose() }
}

function Wait-SessionRunnerEvent($Watcher, $Task, [string]$Event, [DateTime]$Deadline) {
    while ($true) {
        $found = @(Read-SessionRunnerEvents $Task.stdout | Where-Object event -eq $Event)
        if ($found.Count) { return $found[-1] }
        if (Test-Path -LiteralPath $Task.exit) {
            throw "Coordinator exited before $Event; inspect $($Task.exit) and $($Task.stderr)"
        }
        $remaining = ($Deadline - [DateTime]::UtcNow).TotalMilliseconds
        if ($remaining -le 0) { throw "Timed out waiting for $Event; state/evidence retained in $($Task.directory)" }
        $Watcher.Wait([int][Math]::Min([int]::MaxValue, [Math]::Ceiling($remaining)))
    }
}

function Assert-SessionRunnerBudget($Task, [DateTime]$Deadline, [int]$MinimumSeconds = 0) {
    if (Test-Path -LiteralPath $Task.exit) { throw 'Coordinator exited during installation; do not signal Go.' }
    if (($Deadline - [DateTime]::UtcNow).TotalSeconds -le $MinimumSeconds) {
        throw 'Insufficient coordinator installation budget; do not continue service reload or signal Go.'
    }
}

function Request-SessionRunnerReturn([string]$Control, [string]$Coordinator, [string]$RunDirectory) {
    $directory = New-SessionRunnerDirectory (Join-Path $Control ('startup-cancel-' + [Guid]::NewGuid().ToString('N')))
    $watcher = [AnyRemoteSessionWatcher]::new($directory)
    try {
        $task = Start-SessionRunnerTask $directory $Coordinator @('return', '--run-directory', $RunDirectory)
        $requested = Wait-SessionRunnerEvent $watcher $task 'requested' ([DateTime]::UtcNow.AddSeconds(30))
        if ($requested.data.operation -cne 'return') { throw 'Cancellation did not confirm the existing return command.' }
        return @{ requested = $true; evidence = $directory; task = $task.task }
    } finally { $watcher.Dispose() }
}
