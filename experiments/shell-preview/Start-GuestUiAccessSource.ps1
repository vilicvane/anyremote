#Requires -Version 7.0
<#
VM-only diagnostic launcher. Run through a guest SYSTEM management channel, or
pass -ViaSystemTask from the elevated lab manager; this is not the production
installation path. A deployed UIAccess
binary must use the supported signed manifest and protected install location.
This experiment modifies only a duplicate of the logged-on lab user's token.
No certificate store, UAC policy, or account privilege is changed.
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$Directory,
    [Parameter(Mandatory)][ValidateRange(1, 65535)][int]$SessionId,
    [Parameter(Mandatory)][string]$ArgumentsBase64,
    [Parameter(Mandatory)][ValidatePattern('^[0-9A-Fa-f]{64}$')][string]$ExpectedSha256,
    [switch]$ViaSystemTask
)

$ErrorActionPreference = 'Stop'
if ($env:COMPUTERNAME -cne 'ANYREMOTE-LAB') { throw 'Dedicated VM only' }
$identity = [Security.Principal.WindowsIdentity]::GetCurrent()
$Directory = [IO.Path]::GetFullPath($Directory)
if ($Directory -cnotmatch '^C:\\AnyRemoteLab\\shell-preview-20261011\\([0-9a-f]{32})$') {
    throw 'Expected a fresh shell-preview guest run directory'
}
$runId = $Matches[1]
foreach ($path in @('C:\AnyRemoteLab', 'C:\AnyRemoteLab\shell-preview-20261011', $Directory)) {
    if ((Get-Item -LiteralPath $path -Force).Attributes -band [IO.FileAttributes]::ReparsePoint) {
        throw 'Guest scope contains a reparse point'
    }
}
$exe = Join-Path $Directory 'shell-preview.exe'
if ((Get-Item -LiteralPath $exe -Force).Attributes -band [IO.FileAttributes]::ReparsePoint) {
    throw 'Source executable is a reparse point'
}
$receiptPath = Join-Path $Directory 'source-process.json'
if (Test-Path -LiteralPath $receiptPath) { throw 'Source launch receipt already exists; use a fresh run' }
$arguments = @([Text.Encoding]::UTF8.GetString([Convert]::FromBase64String($ArgumentsBase64)) | ConvertFrom-Json)
if ($arguments.Count -lt 2 -or $arguments[0] -cne 'source') { throw 'Only the source subcommand is allowed' }
$values = @{}
$flags = @('--monitor', '--remote-display', '--external-app')
$options = @('--listen', '--cert', '--key', '--token-file', '--app-id', '--log', '--stop-event', '--target-window', '--target-pid')
for ($i = 1; $i -lt $arguments.Count; $i++) {
    $key = [string]$arguments[$i]
    if ($values.ContainsKey($key)) { throw "Repeated source option: $key" }
    if ($key -cin $flags) { $values[$key] = $true; continue }
    if ($key -cnotin $options -or ++$i -ge $arguments.Count) { throw "Invalid source option: $key" }
    $value = [string]$arguments[$i]
    if ($value.IndexOfAny([char[]]"`r`n`0") -ge 0) { throw 'Control character in source option' }
    $values[$key] = $value
}
foreach ($binding in @(
    @('--cert', "$Directory\cert.der"), @('--key', "$Directory\key.der"),
    @('--token-file', "$Directory\token.txt"), @('--log', "$Directory\source.jsonl"),
    @('--stop-event', "Global\AnyRemote.ShellPreview.Stop.$runId")
)) {
    if ($values[$binding[0]] -cne $binding[1]) { throw "Unexpected source scope: $($binding[0])" }
}
if ($values['--listen'] -cnotmatch '^0\.0\.0\.0:([0-9]{4,5})$' -or [int]$Matches[1] -notin 1024..65535) {
    throw 'Unexpected source listen address'
}
if ($values['--app-id'] -cnotmatch '^Appid: .+') { throw 'Missing source AppID' }
if ($values['--target-window'] -cnotmatch '^[1-9][0-9]*$' -or $values['--target-pid'] -cnotmatch '^[1-9][0-9]*$') {
    throw 'UIAccess focus experiment requires a bound APP window and PID'
}
$sid = (Get-LocalUser -Name AnyRemoteLab).SID.Value

if ($identity.User.Value -cne 'S-1-5-18') {
    if (-not $ViaSystemTask) { throw 'Use a guest LocalSystem manager, or pass -ViaSystemTask from the elevated lab manager' }
    if (-not ([Security.Principal.WindowsPrincipal]::new($identity)).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
        throw 'Creating the temporary VM SYSTEM task requires an elevated lab manager'
    }
    if ($PSCommandPath -cne "$Directory\Start-GuestUiAccessSource.ps1") {
        throw 'Run the transferred helper in its exact fresh guest directory'
    }
    if ((Get-Item -LiteralPath $PSCommandPath -Force).Attributes -band [IO.FileAttributes]::ReparsePoint) {
        throw 'SYSTEM helper is a reparse point'
    }
    $taskName = "ShellUiAccess-$runId"
    $taskPath = "\AnyRemoteLab\$taskName"
    $resultPath = Join-Path $Directory 'uiaccess-task-result.json'
    $taskReceiptPath = Join-Path $Directory 'uiaccess-task.json'
    if ((Test-Path -LiteralPath $taskReceiptPath) -or (Test-Path -LiteralPath $resultPath)) {
        throw 'SYSTEM task receipt already exists; inspect that run before retrying'
    }
    $payload = @{
        helper = $PSCommandPath; directory = $Directory; session = $SessionId
        arguments = $ArgumentsBase64; hash = $ExpectedSha256; result = $resultPath; user_sid = $sid
    } | ConvertTo-Json -Compress
    $payload64 = [Convert]::ToBase64String([Text.Encoding]::UTF8.GetBytes($payload))
    $systemCommand = @'
$ErrorActionPreference='Stop'
$payload=[Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('__PAYLOAD__'))|ConvertFrom-Json
$managerSid=[Security.Principal.WindowsIdentity]::GetCurrent().User.Value
try {
 if($env:COMPUTERNAME-cne'ANYREMOTE-LAB'-or$managerSid-cne'S-1-5-18'){throw 'Wrong VM SYSTEM task identity'}
 $json=@(& $payload.helper -Directory $payload.directory -SessionId $payload.session -ArgumentsBase64 $payload.arguments -ExpectedSha256 $payload.hash)-join "`n"
 $receipt=$json|ConvertFrom-Json
 if($receipt.user_sid-cne$payload.user_sid-or$receipt.session_id-ne$payload.session-or$receipt.ui_access-ne$true-or$receipt.elevated-ne$false){throw 'Created process identity assertion failed'}
 $result=@{ok=$true;manager_sid=$managerSid;receipt=$receipt}
}catch{
 $result=@{ok=$false;manager_sid=$managerSid;error=$_.ToString();exception=$_.Exception.ToString();stack=$_.ScriptStackTrace}
}
$temporary=$payload.result+'.pending'
[IO.File]::WriteAllText($temporary,($result|ConvertTo-Json -Depth 12),[Text.UTF8Encoding]::new($false))
[IO.File]::Move($temporary,$payload.result)
'@
    $systemCommand = $systemCommand.Replace('__PAYLOAD__', $payload64)
    $encodedCommand = [Convert]::ToBase64String([Text.Encoding]::Unicode.GetBytes($systemCommand))
    $scheduler = New-Object -ComObject Schedule.Service
    $scheduler.Connect()
    $folder = $scheduler.GetFolder('\AnyRemoteLab')
    $definition = $scheduler.NewTask(0)
    $definition.Principal.UserId = 'S-1-5-18'
    $definition.Principal.LogonType = 5 # TASK_LOGON_SERVICE_ACCOUNT
    $definition.Principal.RunLevel = 1
    # Only the launch handshake has a 45-second deadline. Do not give Task
    # Scheduler an execution timeout that could terminate the running source.
    $definition.Settings.ExecutionTimeLimit = 'PT0S'
    $definition.Settings.DisallowStartIfOnBatteries = $false
    $definition.Settings.StopIfGoingOnBatteries = $false
    $action = $definition.Actions.Create(0)
    $action.Path = 'C:\AnyRemoteLab\pwsh\pwsh.exe'
    $action.Arguments = '-NoProfile -NonInteractive -WindowStyle Hidden -EncodedCommand ' + $encodedCommand
    $action.WorkingDirectory = $Directory
    $taskReceipt = @{
        kind = 'anyremote-shell-preview-uiaccess-task'; task = $taskPath; result = $resultPath
        helper = $PSCommandPath; directory = $Directory; session_id = $SessionId
        state = 'prepared'; launcher_pid = $PID; manager_sid = $identity.User.Value
    }
    [IO.File]::WriteAllText($taskReceiptPath, ($taskReceipt | ConvertTo-Json), [Text.UTF8Encoding]::new($false))
    $eventId = "AnyRemote.UiAccess.$runId"
    $watcher = [IO.FileSystemWatcher]::new($Directory, 'uiaccess-task-result.json')
    $watcher.NotifyFilter = [IO.NotifyFilters]::FileName
    $registered = $false
    $complete = $false
    try {
        $null = Register-ObjectEvent -InputObject $watcher -EventName Renamed -SourceIdentifier $eventId
        $watcher.EnableRaisingEvents = $true
        # TASK_CREATE fails on collision; never replace another task definition.
        $task = $folder.RegisterTaskDefinition($taskName, $definition, 2, 'S-1-5-18', $null, 5)
        $registered = $true
        $taskReceipt.state = 'running'
        [IO.File]::WriteAllText($taskReceiptPath, ($taskReceipt | ConvertTo-Json), [Text.UTF8Encoding]::new($false))
        $null = $task.Run($null)
        if (-not (Test-Path -LiteralPath $resultPath)) { $null = Wait-Event -SourceIdentifier $eventId -Timeout 45 }
        if (-not (Test-Path -LiteralPath $resultPath)) {
            throw "SYSTEM launch outcome unknown after 45 seconds. Retained task $taskPath and receipt $taskReceiptPath; inspect before cleanup or retry."
        }
        $result = Get-Content -LiteralPath $resultPath -Raw | ConvertFrom-Json
        $complete = $true
        if ($result.manager_sid -cne 'S-1-5-18') { throw 'Task result was not produced under LocalSystem' }
        if (-not $result.ok) { throw "VM SYSTEM launch failed: $($result.exception) See $resultPath" }
        $result.receipt | ConvertTo-Json -Compress
    } finally {
        Unregister-Event -SourceIdentifier $eventId -ErrorAction SilentlyContinue
        Get-Event -SourceIdentifier $eventId -ErrorAction SilentlyContinue | Remove-Event
        $watcher.Dispose()
        if ($registered -and $complete) {
            # A completed handshake owns a separately recorded source process;
            # deleting this definition does not terminate that process.
            $folder.DeleteTask($taskName, 0)
            $taskReceipt.state = 'completed-task-removed'
        } elseif ($registered) {
            $taskReceipt.state = 'outcome-unknown-task-retained'
        } else {
            $taskReceipt.state = 'not-registered'
        }
        [IO.File]::WriteAllText($taskReceiptPath, ($taskReceipt | ConvertTo-Json), [Text.UTF8Encoding]::new($false))
    }
    return
}

$nativeSource = @'
using System;
using System.Collections.Generic;
using System.ComponentModel;
using System.IO;
using System.Runtime.InteropServices;
using System.Security.Cryptography;
using System.Security.Principal;
using System.Text;

namespace AnyRemoteShellUiAccessLab {
    public sealed class PendingProcess : IDisposable {
        internal IntPtr ProcessHandle, ThreadHandle;
        internal bool Committed;
        public uint ProcessId { get; internal set; }
        public uint SessionId { get; internal set; }
        public string UserSid { get; internal set; }
        public uint UiAccess { get; internal set; }
        public uint Elevated { get; internal set; }
        public uint IntegrityRid { get; internal set; }
        public long StartTicks { get; internal set; }

        public void ResumeAndCommit() {
            if (Committed || ThreadHandle == IntPtr.Zero) throw new InvalidOperationException("Process already resumed/disposed");
            uint previous = Native.ResumeThread(ThreadHandle);
            if (previous == UInt32.MaxValue) Native.Fail("ResumeThread");
            if (previous != 1) throw new InvalidOperationException("Unexpected source suspension count");
            Committed = true;
        }

        public void Dispose() {
            try {
                // Only this just-created suspended process can be terminated here.
                // Once committed, normal source stop/restore owns its lifecycle.
                if (!Committed && ProcessHandle != IntPtr.Zero) {
                    if (!Native.TerminateProcess(ProcessHandle, 1)) Native.Fail("Terminate failed launch");
                    if (Native.WaitForSingleObject(ProcessHandle, 5000) != 0) throw new InvalidOperationException("Failed launch did not exit");
                }
            } finally {
                if (ThreadHandle != IntPtr.Zero) { Native.CloseHandle(ThreadHandle); ThreadHandle = IntPtr.Zero; }
                if (ProcessHandle != IntPtr.Zero) { Native.CloseHandle(ProcessHandle); ProcessHandle = IntPtr.Zero; }
            }
        }
    }

    public static class Launcher {
        public static PendingProcess Create(string directory, uint session, string expectedSid, string expectedHash, string[] arguments) {
            string exe = Path.Combine(directory, "shell-preview.exe");
            IntPtr user = IntPtr.Zero, duplicate = IntPtr.Zero, originalEnvironment = IntPtr.Zero, environment = IntPtr.Zero;
            PendingProcess child = null;
            using (var image = new FileStream(exe, FileMode.Open, FileAccess.Read, FileShare.Read))
            using (var hash = SHA256.Create())
            using (var privilege = new TcbPrivilege()) {
                try {
                    string actualHash = BitConverter.ToString(hash.ComputeHash(image)).Replace("-", "");
                    if (!String.Equals(actualHash, expectedHash, StringComparison.OrdinalIgnoreCase)) throw new InvalidOperationException("Source executable hash differs");
                    if (!Native.WTSQueryUserToken(session, out user)) Native.Fail("WTSQueryUserToken");
                    VerifyUser(user, session, expectedSid);
                    // TOKEN_ASSIGN_PRIMARY | DUPLICATE | QUERY | ADJUST_DEFAULT.
                    if (!Native.DuplicateTokenEx(user, 0x008B, IntPtr.Zero, 2, 1, out duplicate)) Native.Fail("DuplicateTokenEx");
                    uint enabled = 1;
                    if (!Native.SetTokenInformation(duplicate, 26, ref enabled, 4)) Native.Fail("Set TokenUIAccess on duplicate");
                    if (Native.TokenValue(duplicate, 26) != 1) throw new InvalidOperationException("Duplicate token has no UIAccess");
                    if (!Native.CreateEnvironmentBlock(out originalEnvironment, duplicate, false)) Native.Fail("CreateEnvironmentBlock");
                    environment = UserEnvironment(originalEnvironment, directory);
                    var command = new StringBuilder(Quote(exe));
                    foreach (string argument in arguments) command.Append(' ').Append(Quote(argument));
                    if (command.Length >= 32767) throw new InvalidOperationException("Source command line exceeds Windows limit");
                    var startup = new Native.STARTUPINFO();
                    startup.cb = Marshal.SizeOf<Native.STARTUPINFO>();
                    startup.lpDesktop = @"winsta0\default";
                    Native.PROCESS_INFORMATION created;
                    // Suspended allows verification of the actual process token
                    // before any source code receives the foreground capability.
                    if (!Native.CreateProcessAsUserW(duplicate, exe, command, IntPtr.Zero, IntPtr.Zero,
                        false, 0x08000404, environment, directory, ref startup, out created)) Native.Fail("CreateProcessAsUserW");
                    child = new PendingProcess { ProcessHandle = created.hProcess, ThreadHandle = created.hThread, ProcessId = created.dwProcessId };
                    IntPtr actualToken;
                    if (!Native.OpenProcessToken(created.hProcess, 0x0008, out actualToken)) Native.Fail("Read created process token");
                    try {
                        VerifyUser(actualToken, session, expectedSid);
                        child.SessionId = Native.TokenValue(actualToken, 12);
                        child.UserSid = Native.TokenSid(actualToken, 1);
                        child.UiAccess = Native.TokenValue(actualToken, 26);
                        child.Elevated = Native.TokenValue(actualToken, 20);
                        string integrity = Native.TokenSid(actualToken, 25);
                        child.IntegrityRid = UInt32.Parse(integrity.Substring(integrity.LastIndexOf('-') + 1));
                        if (child.UiAccess != 1) throw new InvalidOperationException("Created process did not retain UIAccess");
                        if (child.IntegrityRid >= 0x3000) throw new InvalidOperationException("Created process unexpectedly has high/system integrity");
                    } finally { Native.CloseHandle(actualToken); }
                    long createdAt, exitedAt, kernel, userTime;
                    if (!Native.GetProcessTimes(created.hProcess, out createdAt, out exitedAt, out kernel, out userTime)) Native.Fail("GetProcessTimes");
                    child.StartTicks = DateTime.FromFileTimeUtc(createdAt).Ticks;
                    // Restore the manager's privilege before transferring child
                    // ownership, so even a restoration error kills the still
                    // suspended child rather than leaking it to the caller.
                    privilege.Dispose();
                    PendingProcess result = child;
                    child = null;
                    return result;
                } finally {
                    try { if (child != null) child.Dispose(); }
                    finally {
                        if (environment != IntPtr.Zero) Marshal.FreeHGlobal(environment);
                        if (originalEnvironment != IntPtr.Zero) Native.DestroyEnvironmentBlock(originalEnvironment);
                        if (duplicate != IntPtr.Zero) Native.CloseHandle(duplicate);
                        if (user != IntPtr.Zero) Native.CloseHandle(user);
                    }
                }
            }
        }

        static void VerifyUser(IntPtr token, uint session, string sid) {
            if (Native.TokenSid(token, 1) != sid || Native.TokenValue(token, 12) != session) throw new InvalidOperationException("Token belongs to a different user or session");
            if (Native.TokenValue(token, 20) != 0) throw new InvalidOperationException("Expected the ordinary, non-elevated lab user token");
        }

        static IntPtr UserEnvironment(IntPtr block, string directory) {
            var entries = new SortedDictionary<string, string>(StringComparer.OrdinalIgnoreCase);
            for (IntPtr item = block; Marshal.ReadInt16(item) != 0;) {
                string entry = Marshal.PtrToStringUni(item);
                int split = entry.IndexOf('=', 1); // preserve special =C: entries
                if (split < 0) throw new InvalidOperationException("Invalid user environment entry");
                entries[entry.Substring(0, split)] = entry.Substring(split + 1);
                item = IntPtr.Add(item, checked((entry.Length + 1) * 2));
            }
            entries["ANYREMOTE_APP_GEOMETRY_LOG"] = Path.Combine(directory, "geometry.jsonl");
            entries["ANYREMOTE_EXPECT_UIACCESS"] = "1";
            var value = new StringBuilder();
            foreach (var entry in entries) value.Append(entry.Key).Append('=').Append(entry.Value).Append('\0');
            value.Append('\0');
            return Marshal.StringToHGlobalUni(value.ToString());
        }

        // Windows argv quoting: backslashes only escape a following quote or
        // the closing quote, rather than PowerShell/shell metacharacters.
        public static string Quote(string value) {
            if (value.IndexOf('\0') >= 0) throw new ArgumentException("NUL in argument");
            var result = new StringBuilder("\"");
            int slashes = 0;
            foreach (char c in value) {
                if (c == '\\') { slashes++; continue; }
                if (c == '"') result.Append('\\', slashes * 2 + 1).Append(c);
                else result.Append('\\', slashes).Append(c);
                slashes = 0;
            }
            return result.Append('\\', slashes * 2).Append('"').ToString();
        }
    }

    sealed class TcbPrivilege : IDisposable {
        IntPtr token;
        Native.TOKEN_PRIVILEGES previous;
        bool changed;
        internal TcbPrivilege() {
            if (!Native.OpenProcessToken(Native.GetCurrentProcess(), 0x0028, out token)) Native.Fail("Open SYSTEM privilege token");
            try {
                if (Native.TokenSid(token, 1) != "S-1-5-18") throw new InvalidOperationException("Launcher process must be LocalSystem");
                Native.LUID luid;
                if (!Native.LookupPrivilegeValueW(null, "SeTcbPrivilege", out luid)) Native.Fail("Lookup SeTcbPrivilege");
                var desired = new Native.TOKEN_PRIVILEGES { Count = 1, Luid = luid, Attributes = 2 };
                int returned;
                if (!Native.AdjustTokenPrivileges(token, false, ref desired, Marshal.SizeOf<Native.TOKEN_PRIVILEGES>(), out previous, out returned)) Native.Fail("Enable SeTcbPrivilege");
                int error = Marshal.GetLastWin32Error();
                if (error != 0) throw new Win32Exception(error, "SeTcbPrivilege unavailable");
                changed = previous.Count != 0;
            } catch { Native.CloseHandle(token); token = IntPtr.Zero; throw; }
        }
        public void Dispose() {
            try {
                if (changed) {
                    Native.TOKEN_PRIVILEGES ignored; int returned;
                    if (!Native.AdjustTokenPrivileges(token, false, ref previous, Marshal.SizeOf<Native.TOKEN_PRIVILEGES>(), out ignored, out returned)) Native.Fail("Restore SeTcbPrivilege");
                    int error = Marshal.GetLastWin32Error();
                    if (error != 0) throw new Win32Exception(error, "SeTcbPrivilege restoration failed");
                }
            } finally {
                changed = false;
                if (token != IntPtr.Zero) { Native.CloseHandle(token); token = IntPtr.Zero; }
            }
        }
    }

    static class Native {
        internal static void Fail(string operation) { throw new Win32Exception(Marshal.GetLastWin32Error(), operation); }
        internal static uint TokenValue(IntPtr token, int kind) {
            uint value; int size;
            if (!GetTokenInformationValue(token, kind, out value, 4, out size)) Fail("GetTokenInformation " + kind);
            return value;
        }
        internal static string TokenSid(IntPtr token, int kind) {
            int size;
            GetTokenInformation(token, kind, IntPtr.Zero, 0, out size);
            if (size <= 0) Fail("GetTokenInformation SID length");
            IntPtr data = Marshal.AllocHGlobal(size);
            try {
                if (!GetTokenInformation(token, kind, data, size, out size)) Fail("GetTokenInformation SID");
                return new SecurityIdentifier(Marshal.ReadIntPtr(data)).Value;
            } finally { Marshal.FreeHGlobal(data); }
        }
        [StructLayout(LayoutKind.Sequential)] internal struct LUID { internal uint Low; internal int High; }
        [StructLayout(LayoutKind.Sequential)] internal struct TOKEN_PRIVILEGES { internal uint Count; internal LUID Luid; internal uint Attributes; }
        [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)] internal struct STARTUPINFO {
            internal int cb; internal string lpReserved, lpDesktop, lpTitle;
            internal uint dwX, dwY, dwXSize, dwYSize, dwXCountChars, dwYCountChars, dwFillAttribute, dwFlags;
            internal ushort wShowWindow, cbReserved2; internal IntPtr lpReserved2, hStdInput, hStdOutput, hStdError;
        }
        [StructLayout(LayoutKind.Sequential)] internal struct PROCESS_INFORMATION { internal IntPtr hProcess, hThread; internal uint dwProcessId, dwThreadId; }
        [DllImport("kernel32.dll")] internal static extern IntPtr GetCurrentProcess();
        [DllImport("kernel32.dll", SetLastError = true)] internal static extern bool CloseHandle(IntPtr handle);
        [DllImport("kernel32.dll", SetLastError = true)] internal static extern uint ResumeThread(IntPtr thread);
        [DllImport("kernel32.dll", SetLastError = true)] internal static extern bool TerminateProcess(IntPtr process, uint code);
        [DllImport("kernel32.dll", SetLastError = true)] internal static extern uint WaitForSingleObject(IntPtr handle, uint milliseconds);
        [DllImport("kernel32.dll", SetLastError = true)] internal static extern bool GetProcessTimes(IntPtr process, out long created, out long exited, out long kernel, out long user);
        [DllImport("advapi32.dll", SetLastError = true)] internal static extern bool OpenProcessToken(IntPtr process, uint access, out IntPtr token);
        [DllImport("advapi32.dll", CharSet = CharSet.Unicode, SetLastError = true)] internal static extern bool LookupPrivilegeValueW(string system, string name, out LUID luid);
        [DllImport("advapi32.dll", SetLastError = true)] internal static extern bool AdjustTokenPrivileges(IntPtr token, bool disableAll, ref TOKEN_PRIVILEGES newState, int length, out TOKEN_PRIVILEGES previous, out int returned);
        [DllImport("advapi32.dll", EntryPoint = "GetTokenInformation", SetLastError = true)] static extern bool GetTokenInformationValue(IntPtr token, int kind, out uint value, int length, out int returned);
        [DllImport("advapi32.dll", SetLastError = true)] static extern bool GetTokenInformation(IntPtr token, int kind, IntPtr value, int length, out int returned);
        [DllImport("advapi32.dll", SetLastError = true)] internal static extern bool SetTokenInformation(IntPtr token, int kind, ref uint value, int length);
        [DllImport("advapi32.dll", SetLastError = true)] internal static extern bool DuplicateTokenEx(IntPtr token, uint access, IntPtr attributes, int impersonation, int type, out IntPtr duplicate);
        [DllImport("wtsapi32.dll", SetLastError = true)] internal static extern bool WTSQueryUserToken(uint session, out IntPtr token);
        [DllImport("userenv.dll", SetLastError = true)] internal static extern bool CreateEnvironmentBlock(out IntPtr environment, IntPtr token, bool inherit);
        [DllImport("userenv.dll", SetLastError = true)] internal static extern bool DestroyEnvironmentBlock(IntPtr environment);
        [DllImport("advapi32.dll", CharSet = CharSet.Unicode, SetLastError = true)] internal static extern bool CreateProcessAsUserW(IntPtr token, string application, StringBuilder command, IntPtr processAttributes, IntPtr threadAttributes, bool inherit, uint flags, IntPtr environment, string directory, ref STARTUPINFO startup, out PROCESS_INFORMATION process);
    }
}
'@

Add-Type -TypeDefinition $nativeSource
$child = [AnyRemoteShellUiAccessLab.Launcher]::Create($Directory, $SessionId, $sid, $ExpectedSha256, [string[]]$arguments)
try {
    $receipt = @{
        pid = $child.ProcessId; start_ticks = $child.StartTicks; exe = $exe; session_id = $child.SessionId
        user_sid = $child.UserSid; ui_access = [bool]$child.UiAccess; elevated = [bool]$child.Elevated
        integrity_rid = $child.IntegrityRid; desktop = 'winsta0\default'; launch = 'vm-system-uiaccess-token'
    }
    # Persist identity before resuming, so even an interrupted launcher leaves
    # enough information for the existing exact-process cleanup entry point.
    $receiptFile = [IO.File]::Open($receiptPath, [IO.FileMode]::CreateNew, [IO.FileAccess]::Write, [IO.FileShare]::Read)
    try {
        $bytes = [Text.UTF8Encoding]::new($false).GetBytes(($receipt | ConvertTo-Json))
        $receiptFile.Write($bytes, 0, $bytes.Length)
        $receiptFile.Flush($true)
    } finally { $receiptFile.Dispose() }
    $child.ResumeAndCommit()
    $receipt | ConvertTo-Json -Compress
} finally { $child.Dispose() }
