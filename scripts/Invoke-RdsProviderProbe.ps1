#Requires -Version 7.0
[CmdletBinding(DefaultParameterSetName = 'Probe')]
param(
    [Parameter(Mandatory, ParameterSetName = 'Probe')]
    [string] $OutDirectory,
    [Parameter(Mandatory, ParameterSetName = 'Probe')]
    [ValidatePattern('^[0-9a-fA-F]{64}$')]
    [string] $ExpectedDllSha256,
    [Parameter(Mandatory, ParameterSetName = 'Recover')]
    [string] $RecoverManifest,
    [switch] $UserConfirmedSequence,
    [switch] $AllowTermServiceRestart,
    [switch] $LabSuppressUmRdpServiceRestart,
    [switch] $LabConnectionSequence,
    [switch] $LabSessionHandoff,
    [switch] $LabAuthenticate,
    [switch] $LabInteractiveDemo,
    [switch] $LabControllerLifetime
)

# This script is prepared for a separately confirmed experiment. It does not
# elevate itself. Run in an elevated, 64-bit PowerShell 7 console only after the
# user approves registering this exact DLL and restarting TermService twice.
# Restarting TermService interrupts its listeners and dependent services.
# The opt-in lab switch temporarily disables only the running UmRdpService
# dependent in the fixed disposable guest and restores its saved startup type.
# If this process is forcibly terminated, finally cannot run. Use the protected
# Recover-RdsProviderProbe.ps1 within the user-confirmed recovery sequence.
# The default probe creates no connections or sessions. LabConnectionSequence
# additionally permits one lab connection with the feature DLL. LabAuthenticate
# permits the protected test account credential; LabInteractiveDemo waits for an
# explicit stop event, with a one-hour safety deadline. LabControllerLifetime
# explicitly replaces that deadline with the guest controller's lifetime.
# No driver is installed here.
# WTSCreateListener is specifically for RDP; it is intentionally not used here.
# References:
# https://learn.microsoft.com/windows/win32/termserv/registering-the-custom-protocol
# https://learn.microsoft.com/windows/win32/termserv/start-sequence
# https://learn.microsoft.com/windows/win32/api/wtsapi32/nf-wtsapi32-wtscreatelistenerw
# https://learn.microsoft.com/windows/win32/api/winsvc/nf-winsvc-changeserviceconfigw

if (-not $UserConfirmedSequence -or -not $AllowTermServiceRestart) {
    throw 'Advance user confirmation of registration and TWO TermService restarts is required. Both -UserConfirmedSequence and -AllowTermServiceRestart must be explicit. A separate recovery invocation must also be covered by the user-confirmed sequence; automatic cleanup is part of the original sequence.'
}
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

$identity = [Security.Principal.WindowsIdentity]::GetCurrent()
$principal = [Security.Principal.WindowsPrincipal]::new($identity)
if (-not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
    throw 'Run from an already elevated administrator console. This script does not trigger UAC.'
}
if (-not [Environment]::Is64BitProcess) { throw '64-bit PowerShell is required.' }

$script:Clsid = '{81FF33AE-3817-461E-A535-2925BF119456}'
$script:ListenerName = 'AnyRemoteProbe'
$script:ClsidKey = "SOFTWARE\Classes\CLSID\$script:Clsid"
$script:ListenerKey = "SYSTEM\CurrentControlSet\Control\Terminal Server\WinStations\$script:ListenerName"
$script:DllName = 'anyremote_rds_provider.dll'
$script:Manifest = $null
$script:Stage = $null
$script:ManifestPath = $null
$script:Registry = [Microsoft.Win32.RegistryKey]::OpenBaseKey(
    [Microsoft.Win32.RegistryHive]::LocalMachine, [Microsoft.Win32.RegistryView]::Registry64)

if (-not ('AnyRemoteRdsProbeNative' -as [type])) {
Add-Type -TypeDefinition @'
using System;
using System.Collections.Generic;
using System.ComponentModel;
using System.Runtime.InteropServices;

public static class AnyRemoteRdsProbeNative {
    [StructLayout(LayoutKind.Sequential)] struct SA { public int Length; public IntPtr Descriptor; public int Inherit; }
    [StructLayout(LayoutKind.Sequential)] struct SESSION { public int Id; public IntPtr Name; public int State; }
    [StructLayout(LayoutKind.Sequential)] struct SERVICE_STATUS_PROCESS {
        public uint Type, State, Accepted, Win32Exit, ServiceExit, Checkpoint, WaitHint, ProcessId, Flags;
    }
    public sealed class SessionEvidence { public int Id; public int State; public ushort Protocol; public bool HasUser; }
    public sealed class ServiceEvidence { public uint ProcessId; public uint State; public uint Win32Exit; }
    [DllImport("wtsapi32.dll", SetLastError=true, CharSet=CharSet.Unicode)] static extern bool WTSEnumerateSessionsW(IntPtr s, uint r, uint v, out IntPtr p, out uint n);
    [DllImport("wtsapi32.dll", SetLastError=true, CharSet=CharSet.Unicode)] static extern bool WTSQuerySessionInformationW(IntPtr s, int id, int c, out IntPtr p, out uint n);
    [DllImport("wtsapi32.dll")] static extern void WTSFreeMemory(IntPtr p);
    [DllImport("kernel32.dll")] public static extern uint WTSGetActiveConsoleSessionId();
    [DllImport("advapi32.dll", SetLastError=true, CharSet=CharSet.Unicode)] static extern bool ConvertStringSecurityDescriptorToSecurityDescriptorW(string s, uint revision, out IntPtr p, out uint length);
    [DllImport("kernel32.dll")] static extern IntPtr LocalFree(IntPtr p);
    [DllImport("kernel32.dll", SetLastError=true, CharSet=CharSet.Unicode)] static extern bool CreateDirectoryW(string p, ref SA s);
    [DllImport("advapi32.dll", CharSet=CharSet.Unicode)] static extern int RegCreateKeyExW(IntPtr root, string path, uint reserved, string cls, uint options, uint access, ref SA sa, out IntPtr key, out uint disposition);
    [DllImport("advapi32.dll")] static extern int RegCloseKey(IntPtr key);
    [DllImport("advapi32.dll", SetLastError=true, CharSet=CharSet.Unicode)] static extern IntPtr OpenSCManagerW(string machine, string db, uint access);
    [DllImport("advapi32.dll", SetLastError=true, CharSet=CharSet.Unicode)] static extern IntPtr OpenServiceW(IntPtr scm, string name, uint access);
    [DllImport("advapi32.dll", SetLastError=true)] static extern bool QueryServiceStatusEx(IntPtr service, int level, out SERVICE_STATUS_PROCESS status, int size, out int needed);
    [DllImport("advapi32.dll")] static extern bool CloseServiceHandle(IntPtr handle);
    [DllImport("advapi32.dll", SetLastError=true, CharSet=CharSet.Unicode)] static extern bool QueryServiceConfigW(IntPtr service, IntPtr config, uint size, out uint needed);
    [DllImport("advapi32.dll", SetLastError=true, CharSet=CharSet.Unicode)] static extern bool QueryServiceConfig2W(IntPtr service, uint level, IntPtr config, uint size, out uint needed);
    [DllImport("advapi32.dll", SetLastError=true, CharSet=CharSet.Unicode)] static extern bool ChangeServiceConfigW(IntPtr service, uint type, uint start, uint error, string binary, string group, IntPtr tag, string dependencies, string account, string password, string display);
    public sealed class StartConfig { public uint StartType; public bool DelayedAutoStart; }
    public static StartConfig UmRdpConfig() { return StartupConfig("UmRdpService"); }
    public static StartConfig StartupConfig(string name) {
        if(name!="TermService" && name!="UmRdpService") throw new ArgumentException("Service out of scope");
        IntPtr scm=OpenSCManagerW(null,null,1); if (scm==IntPtr.Zero) throw new Win32Exception();
        try {
            IntPtr service=OpenServiceW(scm,name,1); if (service==IntPtr.Zero) throw new Win32Exception();
            try {
                uint needed; QueryServiceConfigW(service,IntPtr.Zero,0,out needed);
                if (Marshal.GetLastWin32Error()!=122 || needed<12 || needed>65536) throw new Win32Exception();
                IntPtr config=Marshal.AllocHGlobal(checked((int)needed));
                try {
                    if (!QueryServiceConfigW(service,config,needed,out needed)) throw new Win32Exception();
                    // QUERY_SERVICE_CONFIG begins with ServiceType, StartType, ErrorControl.
                    uint start=unchecked((uint)Marshal.ReadInt32(config,4));
                    if (!QueryServiceConfig2W(service,3,config,4,out needed)) throw new Win32Exception();
                    return new StartConfig { StartType=start, DelayedAutoStart=Marshal.ReadInt32(config)!=0 };
                } finally { Marshal.FreeHGlobal(config); }
            } finally { CloseServiceHandle(service); }
        } finally { CloseServiceHandle(scm); }
    }
    public static void SetUmRdpStartType(uint start) {SetStartupType("UmRdpService",start);}
    public static void SetStartupType(string name,uint start) {
        if(name!="TermService" && name!="UmRdpService") throw new ArgumentException("Service out of scope");
        if (start<2 || start>4) throw new ArgumentOutOfRangeException("start");
        IntPtr scm=OpenSCManagerW(null,null,1); if (scm==IntPtr.Zero) throw new Win32Exception();
        try {
            IntPtr service=OpenServiceW(scm,name,2); if (service==IntPtr.Zero) throw new Win32Exception();
            try {
                // Only StartType changes. Delayed start, triggers, account and
                // every other configuration field remain under SCM ownership.
                if (!ChangeServiceConfigW(service,uint.MaxValue,start,uint.MaxValue,null,null,IntPtr.Zero,null,null,null,null)) throw new Win32Exception();
            } finally { CloseServiceHandle(service); }
        } finally { CloseServiceHandle(scm); }
    }
    static SA Security(string sddl) {
        IntPtr p; uint n;
        if (!ConvertStringSecurityDescriptorToSecurityDescriptorW(sddl, 1, out p, out n)) throw new Win32Exception();
        return new SA { Length=Marshal.SizeOf(typeof(SA)), Descriptor=p, Inherit=0 };
    }
    public static void CreateProtectedDirectory(string path, string sddl) {
        SA sa=Security(sddl);
        try { if (!CreateDirectoryW(path, ref sa)) throw new Win32Exception(); }
        finally { LocalFree(sa.Descriptor); }
    }
    public static void CreateUniqueRegistryKey(string path, string sddl) {
        SA sa=Security(sddl); IntPtr key=IntPtr.Zero; uint disposition;
        try {
            int e=RegCreateKeyExW(new IntPtr(unchecked((int)0x80000002)), path, 0, null, 0, 0xF003F|0x0100, ref sa, out key, out disposition);
            if (e!=0) throw new Win32Exception(e);
            if (disposition!=1) throw new InvalidOperationException("Registry key already exists; refusing to overwrite: "+path);
        } finally { if (key!=IntPtr.Zero) RegCloseKey(key); LocalFree(sa.Descriptor); }
    }
    static byte[] Query(int id, int c) {
        IntPtr p; uint n;
        if (!WTSQuerySessionInformationW(IntPtr.Zero, id, c, out p, out n)) throw new Win32Exception();
        try { byte[] bytes=new byte[n]; Marshal.Copy(p, bytes, 0, checked((int)n)); return bytes; }
        finally { WTSFreeMemory(p); }
    }
    public static SessionEvidence[] Sessions() {
        IntPtr p; uint n;
        if (!WTSEnumerateSessionsW(IntPtr.Zero, 0, 1, out p, out n)) throw new Win32Exception();
        var result=new List<SessionEvidence>(); int size=Marshal.SizeOf(typeof(SESSION));
        try {
            for (int i=0; i<n; i++) {
                SESSION s=(SESSION)Marshal.PtrToStructure(IntPtr.Add(p, checked(i*size)), typeof(SESSION));
                // Listener/down sessions have no user protocol and are not interactive users.
                if (s.State==6 || s.State==8 || s.Id==0) continue;
                byte[] protocol=Query(s.Id, 16), user=Query(s.Id, 5);
                if (protocol.Length<2) throw new InvalidOperationException("Short WTSClientProtocolType result");
                result.Add(new SessionEvidence { Id=s.Id, State=s.State, Protocol=BitConverter.ToUInt16(protocol,0), HasUser=user.Length>=2 && BitConverter.ToUInt16(user,0)!=0 });
            }
            return result.ToArray();
        } finally { WTSFreeMemory(p); }
    }
    public static ServiceEvidence Service() {
        IntPtr scm=OpenSCManagerW(null,null,1); if (scm==IntPtr.Zero) throw new Win32Exception();
        try {
            IntPtr service=OpenServiceW(scm,"TermService",4); if (service==IntPtr.Zero) throw new Win32Exception();
            try {
                SERVICE_STATUS_PROCESS s; int n;
                if (!QueryServiceStatusEx(service,0,out s,Marshal.SizeOf(typeof(SERVICE_STATUS_PROCESS)),out n)) throw new Win32Exception();
                return new ServiceEvidence { ProcessId=s.ProcessId, State=s.State, Win32Exit=s.Win32Exit };
            } finally { CloseServiceHandle(service); }
        } finally { CloseServiceHandle(scm); }
    }
}
'@
}

function Normalize-Path([string] $Path) {
    if ($Path.StartsWith('\\?\')) { throw 'Extended and device paths are not accepted.' }
    return [IO.Path]::GetFullPath($Path).TrimEnd('\', '/')
}

function Assert-NoReparse([string] $Path) {
    $item = [IO.FileInfo]::new($Path)
    if (-not $item.Exists) { $item = [IO.DirectoryInfo]::new($Path) }
    while ($null -ne $item) {
        if ($item.Exists -and ($item.Attributes -band [IO.FileAttributes]::ReparsePoint)) {
            throw "Reparse point is not allowed: $($item.FullName)"
        }
        if ($item -is [IO.FileInfo]) { $item = $item.Directory } else { $item = $item.Parent }
    }
}

function Assert-ProtectedArtifact([string] $Path, [switch] $RequireProtectedDacl) {
    Assert-NoReparse $Path
    if (-not (Test-Path -LiteralPath $Path)) { throw "Protected artifact is missing: $Path" }
    $acl = Get-Acl -LiteralPath $Path
    $trustedOwners = @('S-1-5-18', 'S-1-5-32-544') # SYSTEM and Builtin Administrators
    $owner = $acl.GetOwner([Security.Principal.SecurityIdentifier]).Value
    if ($owner -notin $trustedOwners) { throw "Untrusted owner on protected artifact: $Path ($owner)" }
    if ($RequireProtectedDacl -and -not $acl.AreAccessRulesProtected) {
        throw "Protected directory unexpectedly inherits its DACL: $Path"
    }
    $descriptor = [Security.AccessControl.RawSecurityDescriptor]::new($acl.GetSecurityDescriptorBinaryForm(), 0)
    if ($null -eq $descriptor.DiscretionaryAcl) { throw "A null DACL is not allowed: $Path" }
    # Include write/append, extended attributes, child deletion, attributes,
    # deletion, DACL/owner changes, GENERIC_WRITE, and GENERIC_ALL. Reject grants
    # conservatively even if another deny ACE would negate them.
    $writeMask = [int64]0x500D0156
    foreach ($rule in $acl.GetAccessRules($true, $true, [Security.Principal.SecurityIdentifier])) {
        if ($rule.AccessControlType -eq [Security.AccessControl.AccessControlType]::Allow -and
            $rule.IdentityReference.Value -notin $trustedOwners -and
            (([int64]$rule.FileSystemRights -band $writeMask) -ne 0)) {
            throw "Untrusted write grant on protected artifact: $Path ($($rule.IdentityReference.Value))"
        }
    }
}

function Set-NewFileOwner([string] $Path) {
    # Called only for a file this run just created inside its protected stage.
    Assert-NoReparse $Path
    Assert-ProtectedArtifact (Split-Path -Parent $Path) -RequireProtectedDacl
    $acl = Get-Acl -LiteralPath $Path
    $acl.SetOwner([Security.Principal.SecurityIdentifier]::new('S-1-5-32-544'))
    Set-Acl -LiteralPath $Path -AclObject $acl
    Assert-ProtectedArtifact $Path
}

function Write-Json([string] $Path, $Value) {
    $Path = Normalize-Path $Path
    Assert-NoReparse $Path
    $directory = Split-Path -Parent $Path
    Assert-ProtectedArtifact $directory -RequireProtectedDacl
    $hadDestination = [IO.File]::Exists($Path)
    $destinationAcl = $null
    if ($hadDestination) {
        Assert-ProtectedArtifact $Path
        $destinationAcl = Get-Acl -LiteralPath $Path
    }
    $temporary = Join-Path $directory ('.anyremote-json-' + [Guid]::NewGuid().ToString('N') + '.tmp')
    $ownedTemporary = $false
    $stream = $null
    try {
        $bytes = [Text.UTF8Encoding]::new($false).GetBytes(($Value | ConvertTo-Json -Depth 32))
        $stream = [IO.FileStream]::new($temporary, [IO.FileMode]::CreateNew, [IO.FileAccess]::Write,
            [IO.FileShare]::None, 4096, [IO.FileOptions]::WriteThrough)
        $ownedTemporary = $true
        $stream.Write($bytes, 0, $bytes.Length)
        $stream.Flush($true)
        $stream.Dispose()
        $stream = $null
        if ($hadDestination) {
            # Keep the existing owner and DACL. Replace also retains destination
            # metadata on Windows; a metadata/ACL merge failure is not ignored.
            Set-Acl -LiteralPath $temporary -AclObject $destinationAcl
            Assert-ProtectedArtifact $temporary
            # Ordinary $null binds to an empty string for this .NET string argument.
            [IO.File]::Replace($temporary, $Path, [System.Management.Automation.Language.NullString]::Value)
        } else {
            Set-NewFileOwner $temporary
            [IO.File]::Move($temporary, $Path)
        }
        $ownedTemporary = $false
    } finally {
        if ($null -ne $stream) { $stream.Dispose() }
        if ($ownedTemporary -and [IO.File]::Exists($temporary)) {
            Assert-NoReparse $temporary
            [IO.File]::Delete($temporary)
        }
    }
}

function Save-Manifest {
    if ($null -ne $script:ManifestPath) { Write-Json $script:ManifestPath $script:Manifest }
}

function Write-Evidence([string] $Event, $Detail) {
    if ($null -eq $script:Stage) { return }
    $record = [ordered]@{ utc = [DateTimeOffset]::UtcNow.ToString('o'); event = $Event; detail = $Detail }
    $path = Join-Path $script:Stage 'script-events.jsonl'
    Assert-NoReparse $path
    [IO.File]::AppendAllText($path, (($record | ConvertTo-Json -Depth 20 -Compress) + "`n"), [Text.UTF8Encoding]::new($false))
}

function Assert-ConsoleAndSessions([switch] $AllowStoppedRecovery) {
    $consoleId = [AnyRemoteRdsProbeNative]::WTSGetActiveConsoleSessionId()
    $callerId = [Diagnostics.Process]::GetCurrentProcess().SessionId
    $config = Get-ItemProperty -LiteralPath 'HKLM:\SYSTEM\CurrentControlSet\Services\TermService'
    if ($config.Start -eq 4) { throw 'TermService is disabled; its configuration will not be changed.' }
    if ($config.ServiceSidType -notin @(1, 3)) { throw 'TermService has no enabled service SID; the staged ACL is not suitable.' }
    if ($AllowStoppedRecovery -and [AnyRemoteRdsProbeNative]::Service().State -eq 1) {
        # WTS queries depend on the service being available. A failed restart
        # must not make recovery depend on that same stopped service. This
        # branch permits starting it after registration removal; it never stops
        # a service or session and uses only kernel32/process console identity.
        if ($consoleId -eq [uint32]::MaxValue -or $callerId -le 0 -or $callerId -ne $consoleId) {
            throw 'Stopped-service recovery requires the current physical console session.'
        }
        Write-Evidence 'stopped_service_recovery_preflight' @{ caller_session_id = $callerId; console_session_id = $consoleId; wts_queries_deferred_until_running = $true }
        return
    }
    $sessions = @([AnyRemoteRdsProbeNative]::Sessions())
    $caller = @($sessions | Where-Object { $_.Id -eq $callerId })
    if ($consoleId -eq [uint32]::MaxValue -or $callerId -ne $consoleId -or $caller.Count -ne 1 -or
        $caller[0].State -ne 0 -or $caller[0].Protocol -ne 0 -or -not $caller[0].HasUser) {
        throw 'The caller must be the active physical console user (WTS protocol 0).'
    }
    $otherActive = @($sessions | Where-Object { $_.Id -ne $callerId -and $_.State -in @(0, 1, 2, 3) })
    if ($otherActive.Count -gt 0) { throw 'Another active/connected session exists; refusing to restart TermService.' }
    Write-Evidence 'session_preflight' @{ caller_session_id = $callerId; console_session_id = $consoleId; sessions = $sessions }
}

function Get-DependentStates([string] $Name) {
    foreach ($dependent in (Get-Service -Name $Name).DependentServices) {
        [pscustomobject]@{ name = $dependent.Name; state = [string]$dependent.Status }
        Get-DependentStates $dependent.Name
    }
}

function Remember-ServiceHost {
    $status = [AnyRemoteRdsProbeNative]::Service()
    if ($status.ProcessId -gt 0) {
        $script:Manifest.host_pids = @(@($script:Manifest.host_pids) + [int]$status.ProcessId | Sort-Object -Unique)
        Save-Manifest
    }
    return $status
}

function Open-ProbeServiceProcess([int] $ProcessId) {
    $process = [Diagnostics.Process]::GetProcessById($ProcessId)
    try {
        # Open and retain the actual process handle before Stop. A later lookup
        # by numeric PID cannot establish that this original process exited.
        $null = $process.Handle
        if ($process.HasExited) { throw 'Original service host exited before the stop request.' }
        return $process
    } catch { $process.Dispose(); throw }
}

function Wait-ProbeServiceStop {
    param([uint32] $OriginalProcessId, $OriginalProcess, [int] $TimeoutMilliseconds = 30000)
    if ($TimeoutMilliseconds -lt 1 -or $TimeoutMilliseconds -gt 30000) { throw 'Stop wait must be bounded to 1..30000 milliseconds.' }
    $timer = [Diagnostics.Stopwatch]::StartNew()
    do {
        $status = [AnyRemoteRdsProbeNative]::Service()
        $exited = $OriginalProcess.HasExited
        $stopped = $status.State -eq 1
        $replaced = $status.State -eq 4 -and $status.ProcessId -gt 0 -and
            $status.ProcessId -ne $OriginalProcessId -and $exited
        if ($stopped -or $replaced) {
            return [pscustomobject]@{
                stopped_observed = $stopped; process_replacement_observed = $replaced
                original_process_exit_observed = $exited; original_process_id = $OriginalProcessId
                current = $status; elapsed_milliseconds = $timer.Elapsed.TotalMilliseconds
                observation = $(if ($stopped) { 'stopped observed' } else { 'process replacement observed / stopped interval not observed' })
                process_exit_cause = 'not_determined'
            }
        }
        if ($timer.Elapsed.TotalMilliseconds -ge $TimeoutMilliseconds) { break }
        Start-Sleep -Milliseconds ([int][Math]::Min(100, [Math]::Max(1, $TimeoutMilliseconds - $timer.Elapsed.TotalMilliseconds)))
    } while ($timer.Elapsed.TotalMilliseconds -lt $TimeoutMilliseconds)
    throw "TermService stop was not verified within $TimeoutMilliseconds milliseconds: neither Stopped nor a Running replacement with the original process handle signaled."
}

function Assert-LabServiceScope([string] $Repository = $script:Manifest.repository_directory) {
    if ($Repository -cne 'C:\AnyRemoteLab' -or $env:COMPUTERNAME -cne 'ANYREMOTE-LAB') {
        throw 'Temporary dependent suppression is restricted to the disposable AnyRemote guest.'
    }
    $machine = Get-CimInstance -ClassName Win32_ComputerSystem -OperationTimeoutSec 10
    if ($machine.Manufacturer -ne 'Microsoft Corporation' -or $machine.Model -ne 'Virtual Machine') {
        throw 'Temporary dependent suppression requires the Hyper-V lab guest.'
    }
}
function Get-LabUmRdpConfig { [AnyRemoteRdsProbeNative]::UmRdpConfig() }
function Set-LabUmRdpStartType([uint32] $StartType) { [AnyRemoteRdsProbeNative]::SetUmRdpStartType($StartType) }

function Restore-LabTriggerDependent([switch] $RestoreRunning) {
    if (-not $script:Manifest.Contains('lab_umrdp_restore') -or $null -eq $script:Manifest.lab_umrdp_restore) { return }
    $saved = $script:Manifest.lab_umrdp_restore
    if (-not $saved.pending) { return }
    Assert-LabServiceScope
    if ($saved.start_type -notin @(2,3) -or $saved.delayed_auto -isnot [bool]) { throw 'Invalid saved UmRdpService configuration.' }
    Set-LabUmRdpStartType ([uint32]$saved.start_type)
    $restored = Get-LabUmRdpConfig
    if ($restored.StartType -ne $saved.start_type -or $restored.DelayedAutoStart -ne $saved.delayed_auto) {
        throw 'UmRdpService original startup configuration was not restored exactly.'
    }
    $saved.pending = $false
    Save-Manifest
    Write-Evidence 'lab_dependent_config_restored' @{ name='UmRdpService'; start_type=$restored.StartType; delayed_auto=$restored.DelayedAutoStart }
    # A failed dependency/TermService stop must not leave the originally Running
    # dependent disabled. If TermService is stopped, ordinary recovery starts it
    # before restoring the recorded running_dependents list.
    if ($RestoreRunning -and (Get-Service -Name 'TermService').Status -eq 'Running') {
        $dependent = Get-Service -Name 'UmRdpService'
        if ($dependent.Status -eq 'Stopped') { $dependent.Start() }
        $dependent.WaitForStatus([ServiceProcess.ServiceControllerStatus]::Running, [TimeSpan]::FromSeconds(30))
    }
}
function Suspend-LabTriggerDependent([string[]] $Running) {
    if (-not $script:Manifest.Contains('lab_umrdp_suppression') -or -not $script:Manifest.lab_umrdp_suppression -or
        'UmRdpService' -notin $Running) { return }
    Assert-LabServiceScope
    $original = Get-LabUmRdpConfig
    if ($original.StartType -notin @(2,3)) { throw 'Running UmRdpService has an unexpected startup type; no configuration changed.' }
    # Persist recovery intent before changing SCM configuration. DelayedAutoStart
    # is recorded and verified, never modified by this experiment.
    $script:Manifest.lab_umrdp_restore = @{ pending=$true; start_type=[uint32]$original.StartType; delayed_auto=[bool]$original.DelayedAutoStart }
    Save-Manifest
    Set-LabUmRdpStartType 4
    $disabled = Get-LabUmRdpConfig
    if ($disabled.StartType -ne 4 -or $disabled.DelayedAutoStart -ne $original.DelayedAutoStart) {
        throw 'Temporary UmRdpService suppression did not preserve unrelated configuration.'
    }
    Write-Evidence 'lab_dependent_restart_suppressed' @{ name='UmRdpService'; original_start_type=$original.StartType; delayed_auto=$original.DelayedAutoStart }
}
function Restore-LabTermServiceStartup {
    if (-not $script:Manifest.Contains('lab_termservice_restore') -or -not $script:Manifest.lab_termservice_restore.pending) {return}
    Assert-LabServiceScope
    $saved=$script:Manifest.lab_termservice_restore
    if ($saved.start_type -notin @(2,3) -or $saved.delayed_auto -isnot [bool]) {throw 'Invalid saved TermService startup configuration'}
    [AnyRemoteRdsProbeNative]::SetStartupType('TermService',[uint32]$saved.start_type)
    $restored=[AnyRemoteRdsProbeNative]::StartupConfig('TermService')
    if ($restored.StartType -ne $saved.start_type -or $restored.DelayedAutoStart -ne $saved.delayed_auto) {throw 'TermService startup configuration was not restored'}
    $saved.pending=$false
    Save-Manifest
    Write-Evidence 'lab_termservice_startup_restored' @{start_type=$restored.StartType;delayed_auto=$restored.DelayedAutoStart}
}
function Restart-ProbeTermService([string] $Phase, [scriptblock] $BeforeStart) {
    Restore-LabTermServiceStartup
    Restore-LabTriggerDependent
    try { Restart-ProbeTermServiceCore $Phase $BeforeStart }
    finally {
        try { Restore-LabTermServiceStartup }
        finally { Restore-LabTriggerDependent -RestoreRunning }
    }
}
function Restart-ProbeTermServiceCore([string] $Phase, [scriptblock] $BeforeStart) {
    $before = Remember-ServiceHost
    $stoppedRecovery = $Phase -eq 'remove_probe' -and $before.State -eq 1
    if ($stoppedRecovery) {
        if (-not $script:Manifest.registration_removed -or $script:Manifest.original_termservice_state -ne 'Running') {
            throw 'Stopped-service recovery requires removed probe registration and an originally Running TermService.'
        }
        Assert-ConsoleAndSessions -AllowStoppedRecovery
        Write-Evidence 'service_start_recovery_begin' @{ phase = $Phase; before = $before }
    } else {
        Assert-ConsoleAndSessions
        $dependencies = @(Get-DependentStates 'TermService')
        $abnormal = @($dependencies | Where-Object { $_.state -notin @('Running', 'Stopped') })
        if ($abnormal.Count -gt 0) { throw 'A dependent is paused or transitioning; refusing to stop any service.' }
        # Preserve dependency traversal order for stopping children first and
        # starting parents first. The snapshot above checks every dependency,
        # including ones that were not Running.
        $running = @($dependencies | Where-Object { $_.state -eq 'Running' } | ForEach-Object { $_.name } | Select-Object -Unique)
        $script:Manifest.running_dependents = @(@($script:Manifest.running_dependents) + $running | Select-Object -Unique)
        Save-Manifest
        Write-Evidence 'service_restart_begin' @{ phase = $Phase; before = $before; dependents = $dependencies; running_dependents = $running }
        Suspend-LabTriggerDependent $running
        if ($null -ne $BeforeStart -and $LabConnectionSequence) {
            Assert-LabServiceScope
            $original=[AnyRemoteRdsProbeNative]::StartupConfig('TermService')
            if ($original.StartType -notin @(2,3)) {throw 'Unexpected TermService startup type'}
            $script:Manifest.lab_termservice_restore=@{pending=$true;start_type=[uint32]$original.StartType;delayed_auto=[bool]$original.DelayedAutoStart}
            Save-Manifest
            [AnyRemoteRdsProbeNative]::SetStartupType('TermService',4)
            $disabled=[AnyRemoteRdsProbeNative]::StartupConfig('TermService')
            if ($disabled.StartType -ne 4 -or $disabled.DelayedAutoStart -ne $original.DelayedAutoStart) {
                throw 'Temporary TermService suppression did not preserve the expected configuration'
            }
            Write-Evidence 'lab_termservice_restart_suppressed' @{start_type=$original.StartType;delayed_auto=$original.DelayedAutoStart}
        }
        $stopOrder = @($running)
        [Array]::Reverse($stopOrder)
        foreach ($name in $stopOrder) {
            $dependent = Get-Service -Name $name
            if ($dependent.Status -notin @('Running', 'Stopped')) { throw "Dependent changed to an unsafe state before stop: $name" }
            if ($dependent.Status -eq 'Running') {
                # Do not recursively stop an unrecorded dependency.
                $dependent.Stop($false)
                $dependent.WaitForStatus([ServiceProcess.ServiceControllerStatus]::Stopped, [TimeSpan]::FromSeconds(30))
            }
        }
    }
    $service = Get-Service -Name 'TermService'
    if ($stoppedRecovery -and $service.Status -ne 'Stopped') { throw 'TermService changed state during stopped-service recovery; retry with a fresh preflight.' }
    if (-not $stoppedRecovery -and $service.Status -notin @('Running', 'Stopped')) { throw 'TermService is paused or transitioning; refusing to stop it.' }
    $originalProcess = $null
    $automaticRestart = $false
    try {
        if (-not $stoppedRecovery -and $service.Status -eq 'Running') {
            $stopHost = Remember-ServiceHost
            if ($stopHost.State -ne 4 -or $stopHost.ProcessId -eq 0) { throw 'TermService changed before its stop request.' }
            $originalProcess = Open-ProbeServiceProcess ([int]$stopHost.ProcessId)
            $confirmed = [AnyRemoteRdsProbeNative]::Service()
            if ($confirmed.State -ne 4 -or $confirmed.ProcessId -ne $stopHost.ProcessId -or $originalProcess.HasExited) {
                throw 'TermService host changed while acquiring its process handle; no stop was requested.'
            }
            $service.Stop($false)
            $stopOutcome = Wait-ProbeServiceStop -OriginalProcessId $stopHost.ProcessId -OriginalProcess $originalProcess
            Write-Evidence 'service_stop_outcome' @{ phase = $Phase; outcome = $stopOutcome }
            $automaticRestart = $stopOutcome.process_replacement_observed
            if (-not $automaticRestart) {
                # A trigger can start the service after the Stopped sample too.
                # Revalidate a Running replacement instead of starting it again.
                $service.Refresh()
                if ($service.Status -ne 'Stopped') {
                    $remaining = [int][Math]::Max(1, 30000 - $stopOutcome.elapsed_milliseconds)
                    $stopOutcome = Wait-ProbeServiceStop -OriginalProcessId $stopHost.ProcessId -OriginalProcess $originalProcess -TimeoutMilliseconds $remaining
                    Write-Evidence 'service_stop_outcome_recheck' @{ phase = $Phase; outcome = $stopOutcome }
                    $automaticRestart = $stopOutcome.process_replacement_observed
                }
            }
        }
        if ($null -ne $BeforeStart) {
            if ($automaticRestart -or [AnyRemoteRdsProbeNative]::Service().State -ne 1) {throw 'TermService restarted before offline registration'}
            & $BeforeStart
            if ([AnyRemoteRdsProbeNative]::Service().State -ne 1) {throw 'TermService started during offline registration'}
            Restore-LabTermServiceStartup
        }
        if (-not $automaticRestart) {
            try { $service.Start() } catch {
                # Handle a trigger starting the service between the final
                # Stopped observation and StartService's atomic state check.
                $alreadyRunning = $false
                $exception = $_.Exception
                while ($null -ne $exception) {
                    if ($null -ne $exception.PSObject.Properties['NativeErrorCode'] -and $exception.NativeErrorCode -eq 1056) { $alreadyRunning = $true }
                    $exception = $exception.InnerException
                }
                $current = [AnyRemoteRdsProbeNative]::Service()
                if (-not $alreadyRunning -or $null -eq $originalProcess -or $current.State -ne 4 -or
                    $current.ProcessId -eq 0 -or $current.ProcessId -eq $stopHost.ProcessId -or -not $originalProcess.HasExited) { throw }
                $automaticRestart = $true
                Write-Evidence 'service_start_raced_with_process_replacement' @{
                    phase = $Phase; original_process_id = $stopHost.ProcessId; current = $current
                    original_process_exit_observed = $true; native_error_code = 1056; process_exit_cause = 'not_determined'
                }
            }
        }
        $service.Refresh()
        $service.WaitForStatus([ServiceProcess.ServiceControllerStatus]::Running, [TimeSpan]::FromSeconds(30))
    } finally {
        if ($null -ne $originalProcess) { $originalProcess.Dispose() }
    }
    Restore-LabTriggerDependent
    $restoreErrors = @()
    if ($stoppedRecovery) {
        try { Assert-ConsoleAndSessions } catch { $restoreErrors += "Post-start WTS preflight: $($_.Exception.Message)" }
    }
    $dependentStates = @()
    foreach ($name in $script:Manifest.running_dependents) {
        $itemError = $null
        try {
            $dependent = Get-Service -Name $name
            if ($dependent.Status -ne 'Running') { $dependent.Start() }
            $dependent.WaitForStatus([ServiceProcess.ServiceControllerStatus]::Running, [TimeSpan]::FromSeconds(30))
        } catch {
            $itemError = $_.Exception.Message
            $restoreErrors += "${name}: $itemError"
        }
        try { $itemState = [string](Get-Service -Name $name).Status } catch { $itemState = 'QueryFailed'; $restoreErrors += "${name} status: $($_.Exception.Message)" }
        $dependentStates += @{ name = $name; state = $itemState; error = $itemError }
    }
    $after = $null
    try { $after = Remember-ServiceHost } catch { $restoreErrors += "TermService status: $($_.Exception.Message)" }
    Write-Evidence 'service_restart_result' @{ phase = $Phase; after = $after; dependents = $dependentStates; restoration_errors = $restoreErrors }
    if ($restoreErrors.Count -gt 0) { throw ($restoreErrors -join '; ') }
    return $after
}

function Remove-OwnedRegistration {
    $errors = @()
    foreach ($path in @($script:ListenerKey, $script:ClsidKey)) {
        try {
            $key = $script:Registry.OpenSubKey($path, $false)
            if ($null -eq $key) { continue }
            try { $owner = $key.GetValue('AnyRemoteProbeRunId', $null) } finally { $key.Dispose() }
            if ($owner -ne $script:Manifest.run_id) {
                throw "Registration ownership mismatch; leaving this key untouched: $path"
            }
            # Paths are fixed constants, never read from the manifest or caller.
            $script:Registry.DeleteSubKeyTree($path, $false)
            Write-Evidence 'registration_removed' @{ path = $path }
        } catch { $errors += $_.Exception.Message }
    }
    foreach ($path in @($script:ListenerKey, $script:ClsidKey)) {
        $remaining = $script:Registry.OpenSubKey($path, $false)
        if ($null -ne $remaining) {
            $remaining.Dispose()
            $errors += "Registration still exists: $path"
        }
    }
    $script:Manifest.registration_removed = $errors.Count -eq 0
    Save-Manifest
    if ($errors.Count -gt 0) { throw ($errors -join '; ') }
}

function Get-DllUnloadEvidence {
    $evidence = @()
    $expected = Normalize-Path (Join-Path $script:Stage $script:DllName)
    foreach ($hostId in @($script:Manifest.host_pids | Sort-Object -Unique)) {
        $process = Get-Process -Id $hostId -ErrorAction SilentlyContinue
        if ($null -eq $process) {
            $evidence += @{ pid = $hostId; process_exited = $true; verification_complete = $true; dll_loaded = $false }
            continue
        }
        try {
            $modules = @($process.Modules)
            $matching = @($modules | Where-Object { (Normalize-Path $_.FileName).Equals($expected, [StringComparison]::OrdinalIgnoreCase) })
            $evidence += @{ pid = $hostId; process_exited = $false; verification_complete = $true; dll_loaded = ($matching.Count -gt 0) }
        } catch {
            $evidence += @{ pid = $hostId; process_exited = $false; verification_complete = $false; dll_loaded = $null; error = $_.Exception.Message }
        } finally { $process.Dispose() }
    }
    return $evidence
}

function Assert-ManifestOutput {
    $repo = Normalize-Path $script:Manifest.repository_directory
    $artifacts = Normalize-Path (Join-Path $repo 'artifacts')
    $out = Normalize-Path $script:Manifest.output_directory
    if ($repo -ne $script:Manifest.repository_directory -or
        $artifacts -ne $script:Manifest.artifacts_directory -or
        $out -ne $script:Manifest.output_directory -or
        -not $out.StartsWith($artifacts + '\', [StringComparison]::OrdinalIgnoreCase)) {
        throw 'Output is not bound to the original repository artifacts directory.'
    }
    if (-not [IO.Directory]::Exists($out)) { throw 'The protected output directory no longer exists.' }
    Assert-NoReparse $out
    Assert-ProtectedArtifact $out -RequireProtectedDacl
}

function Export-Evidence {
    Assert-ManifestOutput
    $out = $script:Manifest.output_directory
    foreach ($name in @('manifest.json', 'script-events.jsonl', 'result.json', 'Recover-RdsProviderProbe.ps1')) {
        $source = Join-Path $script:Stage $name
        if ([IO.File]::Exists($source)) {
            $target = Join-Path $out $name
            Assert-NoReparse $target
            [IO.File]::Copy($source, $target, $true)
        }
    }
    foreach ($file in Get-ChildItem -LiteralPath (Join-Path $script:Stage 'logs') -File) {
        if ($file.Name -notmatch '^provider-events-[0-9]+\.jsonl$') { continue }
        Assert-NoReparse $file.FullName
        $target = Join-Path $out $file.Name
        Assert-NoReparse $target
        [IO.File]::Copy($file.FullName, $target, $true)
    }
}

$programData = Normalize-Path ([Environment]::GetFolderPath([Environment+SpecialFolder]::CommonApplicationData))
Assert-NoReparse $programData
$callerSid = $identity.User.Value
$serviceSid = ([Security.Principal.NTAccount]::new('NT SERVICE', 'TermService')).Translate([Security.Principal.SecurityIdentifier]).Value
# Protected at creation: only SYSTEM/admins can replace executables or runner.
$fileSddl = "O:BAG:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;0x1200a9;;;$callerSid)(A;OICI;0x1200a9;;;$serviceSid)"
$logSddl = "O:BAG:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;0x1200a9;;;$callerSid)(A;OICI;0x1301bf;;;$serviceSid)"
$keySddl = "O:BAG:BAD:P(A;CI;KA;;;SY)(A;CI;KA;;;BA)(A;CI;KR;;;$callerSid)(A;CI;KR;;;$serviceSid)"

if ($PSCmdlet.ParameterSetName -eq 'Recover') {
    $script:ManifestPath = Normalize-Path $RecoverManifest
    Assert-NoReparse $script:ManifestPath
    $script:Stage = Split-Path -Parent $script:ManifestPath
    if ((Split-Path -Parent $script:Stage) -ne $programData -or
        (Split-Path -Leaf $script:Stage) -notmatch '^AnyRemoteRdsProviderProbe-[0-9a-f]{32}$' -or
        (Split-Path -Leaf $script:ManifestPath) -ne 'manifest.json') {
        throw 'Recovery accepts only a manifest in the fixed protected ProgramData run directory.'
    }
    # Check security before trusting any manifest fields or emitting evidence.
    Assert-ProtectedArtifact $script:Stage -RequireProtectedDacl
    Assert-ProtectedArtifact $script:ManifestPath
    Assert-ProtectedArtifact (Join-Path $script:Stage 'ProbeRunner.ps1')
    $loadedManifest = Get-Content -LiteralPath $script:ManifestPath -Raw | ConvertFrom-Json
    $script:Manifest = [ordered]@{}
    foreach ($property in $loadedManifest.PSObject.Properties) { $script:Manifest[$property.Name] = $property.Value }
    if ($script:Manifest.clsid -ne $script:Clsid -or $script:Manifest.listener -ne $script:ListenerName -or
        $script:Manifest.stage_directory -ne $script:Stage -or
        (Split-Path -Leaf $script:Stage) -ne ('AnyRemoteRdsProviderProbe-' + $script:Manifest.run_id)) {
        throw 'Recovery manifest does not match the fixed probe identity.'
    }
    Assert-ManifestOutput
    # Restore a persisted temporary configuration before WTS preflight: a failed
    # prior stop can leave TermService stopped and WTS unavailable.
    Restore-LabTriggerDependent
    Assert-ConsoleAndSessions -AllowStoppedRecovery
} else {
    Assert-ConsoleAndSessions
    if ([AnyRemoteRdsProbeNative]::Service().State -ne 4) { throw 'TermService must already be Running before this experiment.' }
    foreach ($path in @($script:ClsidKey, $script:ListenerKey)) {
        $existing = $script:Registry.OpenSubKey($path, $false)
        if ($null -ne $existing) { $existing.Dispose(); throw "Registration already exists; refusing to overwrite: $path" }
    }
    $repo = Normalize-Path (Join-Path $PSScriptRoot '..')
    if ($LabSuppressUmRdpServiceRestart) { Assert-LabServiceScope -Repository $repo }
    $sourceDll = Normalize-Path (Join-Path $repo ('target\debug\' + $script:DllName))
    Assert-NoReparse $sourceDll
    if ((Get-FileHash -LiteralPath $sourceDll -Algorithm SHA256).Hash -ne $ExpectedDllSha256) { throw 'Source DLL SHA-256 does not match the reviewed hash.' }
    $artifacts = Normalize-Path (Join-Path $repo 'artifacts')
    $out = Normalize-Path $(if ([IO.Path]::IsPathRooted($OutDirectory)) { $OutDirectory } else { Join-Path $repo $OutDirectory })
    if (-not $out.StartsWith($artifacts + '\', [StringComparison]::OrdinalIgnoreCase)) { throw 'Output must be a new directory below repository artifacts.' }
    Assert-NoReparse $out
    if (-not [IO.Directory]::Exists((Split-Path -Parent $out))) { throw 'Output parent directory must already exist.' }
    $runId = [Guid]::NewGuid().ToString('N')
    $script:Stage = Join-Path $programData ('AnyRemoteRdsProviderProbe-' + $runId)
    [AnyRemoteRdsProbeNative]::CreateProtectedDirectory($script:Stage, $fileSddl)
    [AnyRemoteRdsProbeNative]::CreateProtectedDirectory((Join-Path $script:Stage 'logs'), $logSddl)
    [AnyRemoteRdsProbeNative]::CreateProtectedDirectory($out, $fileSddl)
    $stagedDll = Join-Path $script:Stage $script:DllName
    [IO.File]::Copy($sourceDll, $stagedDll, $false)
    Set-NewFileOwner $stagedDll
    if ((Get-FileHash -LiteralPath $stagedDll -Algorithm SHA256).Hash -ne $ExpectedDllSha256) { throw 'Staged DLL SHA-256 mismatch; nothing has been registered.' }
    [IO.File]::Copy($PSCommandPath, (Join-Path $script:Stage 'ProbeRunner.ps1'), $false)
    Set-NewFileOwner (Join-Path $script:Stage 'ProbeRunner.ps1')
    $script:ManifestPath = Join-Path $script:Stage 'manifest.json'
    $script:Manifest = [ordered]@{
        schema = 1; run_id = $runId; clsid = $script:Clsid; listener = $script:ListenerName
        stage_directory = $script:Stage; repository_directory = $repo; artifacts_directory = $artifacts
        output_directory = $out; expected_dll_sha256 = $ExpectedDllSha256.ToLowerInvariant()
        service_sid = $serviceSid; caller_sid = $callerSid; observation_seconds = 60; original_termservice_state = 'Running'
        host_pids = @(); running_dependents = @(); activation_restart_attempted = $false
        lab_umrdp_suppression = [bool]$LabSuppressUmRdpServiceRestart; lab_umrdp_restore = $null
        registration_removed = $false; cleanup_restart_complete = $false; created_utc = [DateTimeOffset]::UtcNow.ToString('o')
    }
    Save-Manifest
    $recovery = @'
param([switch] $UserConfirmedSequence, [switch] $AllowTermServiceRestart)
# Run only within a user-confirmed recovery sequence covering its service restart.
& '__RUNNER__' -RecoverManifest '__MANIFEST__' -UserConfirmedSequence:$UserConfirmedSequence -AllowTermServiceRestart:$AllowTermServiceRestart
'@
    $recovery = $recovery.Replace('__RUNNER__', (Join-Path $script:Stage 'ProbeRunner.ps1').Replace("'", "''")).Replace('__MANIFEST__', $script:ManifestPath.Replace("'", "''"))
    [IO.File]::WriteAllText((Join-Path $script:Stage 'Recover-RdsProviderProbe.ps1'), $recovery, [Text.UTF8Encoding]::new($false))
    Set-NewFileOwner (Join-Path $script:Stage 'Recover-RdsProviderProbe.ps1')
}

$failure = $null
$cleanupErrors = @()
$observedHost = $null
$connectionTrigger = [IntPtr]::Zero
$connectionDone = [IntPtr]::Zero
$displayReady = [IntPtr]::Zero
$authentication = [IntPtr]::Zero
$demoStop = [IntPtr]::Zero
$controllerLease = $null
$handoffAttempted = $false
$originalSession = [Diagnostics.Process]::GetCurrentProcess().SessionId
if ($LabSessionHandoff -and (-not $LabConnectionSequence -or $env:COMPUTERNAME -cne 'ANYREMOTE-LAB')) { throw 'Handoff requires the fixed VM connection experiment' }
if ($LabAuthenticate -and (-not $LabConnectionSequence -or $LabSessionHandoff -or $env:COMPUTERNAME -cne 'ANYREMOTE-LAB')) { throw 'Authentication requires the fixed VM connection experiment without manual handoff' }
if ($LabInteractiveDemo -and -not $LabAuthenticate) {throw 'Interactive demo requires lab authentication'}
if ($LabControllerLifetime -and -not $LabInteractiveDemo) {throw 'Controller lifetime requires an interactive lab demo'}
try {
if ($LabConnectionSequence) {
    Assert-LabServiceScope
    Add-Type -TypeDefinition @'
using System;
using System.ComponentModel;
using System.Runtime.InteropServices;
using System.Threading;
public sealed class AnyRemoteControllerLifetime : IDisposable {
    [StructLayout(LayoutKind.Sequential)] struct SA {public int Length;public IntPtr Descriptor;public int Inherit;}
    [DllImport("advapi32.dll",CharSet=CharSet.Unicode,SetLastError=true)] static extern bool ConvertStringSecurityDescriptorToSecurityDescriptorW(string s,uint r,out IntPtr p,out uint n);
    [DllImport("kernel32.dll",CharSet=CharSet.Unicode,SetLastError=true)] static extern IntPtr CreateMutexW(ref SA sa,bool owned,string name);
    [DllImport("kernel32.dll",SetLastError=true)] static extern bool ReleaseMutex(IntPtr h);
    [DllImport("kernel32.dll")] static extern bool CloseHandle(IntPtr h);
    [DllImport("kernel32.dll")] static extern IntPtr LocalFree(IntPtr h);
    [DllImport("kernel32.dll")] static extern uint GetCurrentThreadId();
    readonly ManualResetEvent ready=new ManualResetEvent(false);
    readonly ManualResetEvent release=new ManualResetEvent(false);
    readonly Thread owner;
    Exception failure;
    bool disposed;
    public uint OwnerThreadId {get;private set;}
    public AnyRemoteControllerLifetime() {
        // A dedicated native thread owns the mutex: PowerShell pipeline thread
        // reuse must not accidentally release or abandon the controller lease.
        owner=new Thread(Run);owner.IsBackground=true;owner.Name="AnyRemote session controller lifetime";owner.Start();
        if(!ready.WaitOne(5000)){
            release.Set();
            if(owner.Join(5000)){ready.Dispose();release.Dispose();}
            throw new TimeoutException("Controller owner thread did not initialize");
        }
        if(failure!=null){Dispose();throw new InvalidOperationException("Controller lifetime creation failed",failure);}
    }
    void Run() {
        IntPtr descriptor=IntPtr.Zero,mutex=IntPtr.Zero;
        bool owned=false;
        try {
            uint bytes;
            if(!ConvertStringSecurityDescriptorToSecurityDescriptorW("D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;GA;;;NS)",1,out descriptor,out bytes))throw new Win32Exception();
            var sa=new SA{Length=Marshal.SizeOf(typeof(SA)),Descriptor=descriptor};
            mutex=CreateMutexW(ref sa,true,"Global\\AnyRemoteLab-RdsControllerLifetime-v11");
            int error=Marshal.GetLastWin32Error();
            if(mutex==IntPtr.Zero)throw new Win32Exception(error);
            if(error==183)throw new InvalidOperationException("Controller lifetime mutex already exists");
            owned=true;OwnerThreadId=GetCurrentThreadId();ready.Set();release.WaitOne();
        }catch(Exception error){failure=error;}
        finally{
            if(owned&&!ReleaseMutex(mutex))failure=new Win32Exception(Marshal.GetLastWin32Error(),"Release controller lifetime");
            if(mutex!=IntPtr.Zero)CloseHandle(mutex);
            if(descriptor!=IntPtr.Zero)LocalFree(descriptor);
            ready.Set();
        }
    }
    public void Dispose() {
        if(disposed)return;
        release.Set();
        if(!owner.Join(5000))throw new TimeoutException("Controller owner thread did not stop; lifetime retained");
        disposed=true;
        ready.Dispose();release.Dispose();
        if(failure!=null)throw new InvalidOperationException("Controller lifetime failure",failure);
    }
}
public static class AnyRemoteConnectionEvents {
    [StructLayout(LayoutKind.Sequential)] struct SA {public int Length;public IntPtr Descriptor;public int Inherit;}
    [DllImport("advapi32.dll",CharSet=CharSet.Unicode,SetLastError=true)] static extern bool ConvertStringSecurityDescriptorToSecurityDescriptorW(string s,uint r,out IntPtr p,out uint n);
    [DllImport("kernel32.dll",CharSet=CharSet.Unicode,SetLastError=true)] static extern IntPtr CreateEventW(ref SA sa,bool manual,bool initial,string name);
    [DllImport("kernel32.dll")] static extern IntPtr LocalFree(IntPtr p);
    [DllImport("kernel32.dll")] public static extern uint WaitForSingleObject(IntPtr h,uint ms);
    [DllImport("kernel32.dll")] public static extern bool CloseHandle(IntPtr h);
    [DllImport("kernel32.dll")] public static extern bool SetEvent(IntPtr h);
    [DllImport("wtsapi32.dll",CharSet=CharSet.Unicode,SetLastError=true)] public static extern bool WTSConnectSessionW(uint source,uint target,string password,bool wait);
    public static IntPtr Create(string name,bool manual,bool initial) {
        IntPtr p;uint n;if(!ConvertStringSecurityDescriptorToSecurityDescriptorW("D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;GA;;;NS)",1,out p,out n))throw new Win32Exception();
        try {var sa=new SA {Length=Marshal.SizeOf(typeof(SA)),Descriptor=p};var h=CreateEventW(ref sa,manual,initial,name);int e=Marshal.GetLastWin32Error();if(h==IntPtr.Zero)throw new Win32Exception(e);if(e==183){CloseHandle(h);throw new InvalidOperationException("Experiment event already exists");}return h;}finally{LocalFree(p);}
    }
}
'@
    $connectionDone = [AnyRemoteConnectionEvents]::Create('Global\AnyRemoteLab-RdsDone-v10',$true,$false)
    $connectionTrigger = [AnyRemoteConnectionEvents]::Create('Global\AnyRemoteLab-RdsConnect-v10',$false,$false)
    if ($LabSessionHandoff) { $displayReady = [AnyRemoteConnectionEvents]::Create('Global\AnyRemoteLab-RdsDisplayReady-v11',$true,$false) }
    if ($LabAuthenticate) { $authentication = [AnyRemoteConnectionEvents]::Create('Global\AnyRemoteLab-RdsAuthenticate-v11',$true,$true) }
    if ($LabInteractiveDemo) { $demoStop = [AnyRemoteConnectionEvents]::Create('Global\AnyRemoteLab-RdsDemoStop-v11',$true,$false) }
    if ($LabControllerLifetime) {
        $controllerLease = [AnyRemoteControllerLifetime]::new()
        $controller = [Diagnostics.Process]::GetCurrentProcess()
        $lifetime = @{
            mode = 'controller'; expires_utc = $null; maximum_seconds = $null
            owner_pid = $controller.Id; owner_start_ticks = $controller.StartTime.ToUniversalTime().Ticks
            owner_thread_id = $controllerLease.OwnerThreadId
            mutex = 'Global\AnyRemoteLab-RdsControllerLifetime-v11'; created_utc = [DateTimeOffset]::UtcNow.ToString('o')
            stop_event = 'Global\AnyRemoteLab-RdsDemoStop-v11'; task_execution_limit = 'PT0S'
        }
        $controller.Dispose()
        $script:Manifest['controller_lifetime'] = $lifetime
        Save-Manifest
        Write-Json (Join-Path $out 'controller-lifetime.json') $lifetime
        Write-Evidence 'controller_lifetime_started' $lifetime
    }
}
    if ($PSCmdlet.ParameterSetName -eq 'Probe') {
        $registerProbe = {
            foreach ($path in @($script:ClsidKey, $script:ListenerKey)) {
                [AnyRemoteRdsProbeNative]::CreateUniqueRegistryKey($path, $keySddl)
                $key = $script:Registry.OpenSubKey($path, $true)
                try {
                    $key.SetValue('AnyRemoteProbeRunId', $script:Manifest.run_id, [Microsoft.Win32.RegistryValueKind]::String)
                    if ($path -eq $script:ClsidKey) {
                        $key.SetValue('', 'AnyRemote temporary callback-only RDS probe')
                        $inproc = $key.CreateSubKey('InprocServer32', $true)
                        try {
                            $inproc.SetValue('', (Join-Path $script:Stage $script:DllName), [Microsoft.Win32.RegistryValueKind]::String)
                            $inproc.SetValue('ThreadingModel', 'Free', [Microsoft.Win32.RegistryValueKind]::String)
                        } finally { $inproc.Dispose() }
                    } else {
                        $key.SetValue('LoadableProtocol_Object', $script:Clsid, [Microsoft.Win32.RegistryValueKind]::String)
                        $key.SetValue('fEnableWinStation', 1, [Microsoft.Win32.RegistryValueKind]::DWord)
                    }
                    $key.Flush()
                } finally { $key.Dispose() }
                Write-Evidence 'registration_created' @{ path = $path }
            }
        }
        $script:Manifest.activation_restart_attempted = $true
        Save-Manifest
        if ($LabConnectionSequence) {
            $observedHost = Restart-ProbeTermService 'activate_probe' $registerProbe
        } else {
            # Preserve the passive host probe's original registration sequence;
            # startup suppression is limited to the disposable connection lab.
            & $registerProbe
            $observedHost = Restart-ProbeTermService 'activate_probe'
        }
        Write-Evidence 'observation_begin' @{ termservice_host_pid = $observedHost.ProcessId; connection_sequence = [bool]$LabConnectionSequence }
        if ($LabConnectionSequence) {
            if ($LabAuthenticate) { $handoffAttempted = $true }
            if (-not [AnyRemoteConnectionEvents]::SetEvent($connectionTrigger)) {throw 'Connection trigger failed'}
            if ($LabSessionHandoff) {
                if ([AnyRemoteConnectionEvents]::WaitForSingleObject($displayReady,15000) -ne 0) {throw 'Remote display did not become ready'}
                $events = @(Get-Content (Join-Path $script:Stage "logs/provider-events-$($observedHost.ProcessId).jsonl") | ForEach-Object { $_ | ConvertFrom-Json })
                $ready = @($events | Where-Object callback -eq 'Display1.OnDriverLoad')
                if ($ready.Count -ne 1) {throw 'Expected exactly one remote display session'}
                $remoteSession = [uint32]$ready[0].session_id
                $sessions = @([AnyRemoteRdsProbeNative]::Sessions())
                $target = @($sessions | Where-Object Id -eq $remoteSession)
                Write-Evidence 'handoff_begin' @{source=$originalSession;target=$remoteSession;sessions=$sessions}
                # The service's pre-logon session may not yet appear in WTS enumeration.
                # Its ID came from our sole connection's successful driver callback.
                if ($target.Count -gt 1 -or ($target.Count -eq 1 -and $target[0].HasUser) -or $remoteSession -eq $originalSession -or $remoteSession -eq 0) {throw 'Unexpected handoff target'}
                $handoffAttempted = $true
                if (-not [AnyRemoteConnectionEvents]::WTSConnectSessionW($originalSession,$remoteSession,'',$true)) {throw [ComponentModel.Win32Exception]::new()}
                Write-Evidence 'handoff_complete' @{source=$originalSession;target=$remoteSession;console=[AnyRemoteRdsProbeNative]::WTSGetActiveConsoleSessionId();sessions=@([AnyRemoteRdsProbeNative]::Sessions())}
            }
            $waitLimit = if($LabControllerLifetime){[uint32]::MaxValue}elseif($LabInteractiveDemo){3615000}else{45000}
            $waitResult = [AnyRemoteConnectionEvents]::WaitForSingleObject($connectionDone,$waitLimit)
            Write-Evidence 'connection_probe_wait' @{ result = $waitResult; completion_observed = ($waitResult -eq 0) }
        } else {
            $timer = [Diagnostics.Stopwatch]::StartNew()
            while ($timer.Elapsed.TotalSeconds -lt 60) { Start-Sleep -Milliseconds 500 }
        }
        Write-Evidence 'observation_complete' (Remember-ServiceHost)
    }
} catch {
    $failure = $_.Exception.ToString()
    Write-Evidence 'probe_error' @{ error = $failure }
} finally {
    if ($controllerLease) {
        try { $controllerLease.Dispose(); Write-Evidence 'controller_lifetime_released' @{owner_pid=$PID} }
        catch { $cleanupErrors += $_.Exception.ToString() }
    }
    if ($handoffAttempted) {
        try {
            $console = [AnyRemoteRdsProbeNative]::WTSGetActiveConsoleSessionId()
            if ($console -eq [uint32]::MaxValue) {throw 'No console session available for restoration'}
            if ($console -ne $originalSession -and -not [AnyRemoteConnectionEvents]::WTSConnectSessionW($originalSession,$console,'',$true)) {throw [ComponentModel.Win32Exception]::new()}
            Write-Evidence 'handoff_console_restored' @{source=$originalSession;console=[AnyRemoteRdsProbeNative]::WTSGetActiveConsoleSessionId();sessions=@([AnyRemoteRdsProbeNative]::Sessions())}
        } catch { $cleanupErrors += $_.Exception.ToString() }
    }
    if ($displayReady -ne [IntPtr]::Zero) { [void][AnyRemoteConnectionEvents]::CloseHandle($displayReady) }
    if ($demoStop -ne [IntPtr]::Zero) { [void][AnyRemoteConnectionEvents]::CloseHandle($demoStop) }
    if ($authentication -ne [IntPtr]::Zero) { [void][AnyRemoteConnectionEvents]::CloseHandle($authentication) }
    if ($connectionTrigger -ne [IntPtr]::Zero) { [void][AnyRemoteConnectionEvents]::CloseHandle($connectionTrigger) }
    if ($connectionDone -ne [IntPtr]::Zero) { [void][AnyRemoteConnectionEvents]::CloseHandle($connectionDone) }
    try { Remove-OwnedRegistration } catch { $cleanupErrors += $_.Exception.ToString() }
    # A failed manifest save can precede the recorded activation flag even when
    # TermService has loaded the registration. Explicit recovery must unload it.
    if ($PSCmdlet.ParameterSetName -eq 'Recover' -or $script:Manifest.activation_restart_attempted) {
        try {
            if (-not $script:Manifest.registration_removed) { throw 'Registration removal is not verified; refusing a restart that could reload the provider.' }
            $null = Restart-ProbeTermService 'remove_probe'
            $script:Manifest.cleanup_restart_complete = $true
            Save-Manifest
        } catch { $cleanupErrors += $_.Exception.ToString() }
    }
    $unload = @(Get-DllUnloadEvidence)
    $unloadVerified = @($unload | Where-Object { -not $_.verification_complete -or $_.dll_loaded }).Count -eq 0
    $hostLogs = @()
    foreach ($hostId in $script:Manifest.host_pids) {
        $path = Join-Path (Join-Path $script:Stage 'logs') "provider-events-$hostId.jsonl"
        if ([IO.File]::Exists($path)) { $hostLogs += @{ pid = $hostId; filename = [IO.Path]::GetFileName($path); bytes = ([IO.FileInfo]::new($path)).Length } }
    }
    $result = [ordered]@{
        schema = 1; run_id = $script:Manifest.run_id; stage_directory = $script:Stage
        failure = $failure; cleanup_errors = $cleanupErrors; registration_removed = $script:Manifest.registration_removed
        cleanup_restart_complete = $script:Manifest.cleanup_restart_complete; host_module_checks = $unload
        dll_unload_verified_for_observed_service_hosts = $unloadVerified; service_host_logs = $hostLogs
        callback_success_requires_review = $true
        no_callbacks_is_inconclusive = 'A missing callback does not distinguish client SKU support, registration requirements, COM failure, and loading policy.'
        protected_stage_retained = $true
        recovery_script = (Join-Path $script:Stage 'Recover-RdsProviderProbe.ps1')
    }
    Write-Json (Join-Path $script:Stage 'result.json') $result
    Write-Evidence 'finished' $result
    try { Export-Evidence } catch { Write-Warning "Evidence export failed; protected originals remain at $script:Stage. $($_.Exception.Message)" }
    $script:Registry.Dispose()
    Write-Output ($result | ConvertTo-Json -Depth 20)
}
if ($null -ne $failure -or $cleanupErrors.Count -gt 0 -or -not $unloadVerified) {
    throw "Probe or cleanup needs review. Protected evidence and recovery script remain at $script:Stage. No staged files were deleted."
}
