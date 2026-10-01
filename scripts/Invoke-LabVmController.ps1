#Requires -Version 7.0
[CmdletBinding()]
param(
    [Parameter(Mandatory)][Guid] $VmId,
    [Parameter(Mandatory)][string] $LabRoot,
    [Parameter(Mandatory)][string] $ExchangeDirectory,
    [PSCredential] $GuestCredential,
    [switch] $GuestWorkerProcess,
    [string] $WorkerSourceSha256
)

# Run only in a dedicated, already elevated pwsh -File process. The caller
# must protect this script before elevation. This file never requests UAC.
# Publish UTF-8 inbox/<UUID>.json by renaming a completed temporary file:
# {"id":"UUID","action":"status","timeoutSeconds":60,"args":{}}
# Read outbox/<UUID>.json. An accepted marker without a response means the
# outcome is unknown: never replay that ID. Guest actions run in a fresh,
# bounded child process; their timeout does not end the controller. A host
# Hyper-V action timeout still ends this process, and may finish in Hyper-V.
# Guest code/output and TypeText can contain secrets: no request body is logged.
# Guest stdout is intentionally returned to the requester in its response.
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
if ($PSVersionTable.PSEdition -ne 'Core' -or -not [Environment]::Is64BitProcess) {
    throw 'An already elevated 64-bit PowerShell 7 process is required.'
}
$principal = [Security.Principal.WindowsPrincipal]::new([Security.Principal.WindowsIdentity]::GetCurrent())
if (-not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
    throw 'This controller does not elevate itself; start an approved elevated process.'
}
if (@([Environment]::GetCommandLineArgs() | Where-Object { $_ -in @('-File', '-f') }).Count -eq 0) {
    throw 'Use a dedicated pwsh -File process; timeout exits that process.'
}
if ($VmId -eq [Guid]::Empty) { throw 'An explicit nonempty VM ID is required.' }

function Get-LabPath([string] $Path) {
    if ($Path -notmatch '^[A-Za-z]:[\\/]' -or $Path.Substring(2).Contains(':')) {
        throw 'Only absolute local drive paths are allowed.'
    }
    $full = [IO.Path]::GetFullPath($Path).TrimEnd('\', '/')
    if ($full.Length -lt 4) { throw 'A drive root cannot be a lab directory.' }
    return $full
}
function Assert-LabDescendant([string] $Path, [string] $Root) {
    if (-not $Path.StartsWith($Root.TrimEnd('\') + '\', [StringComparison]::OrdinalIgnoreCase)) {
        throw 'Path is outside the approved directory.'
    }
}
function Assert-LabLeaf([string] $Name) {
    if ($Name -notmatch '^[A-Za-z0-9][A-Za-z0-9_.-]{0,119}$' -or $Name.EndsWith('.') -or
        $Name -match '^(?i:CON|PRN|AUX|NUL|COM[1-9]|LPT[1-9])(?:\.|$)') {
        throw 'hostFile must be a plain, non-device file name.'
    }
}
function Assert-LabKeys([System.Collections.IDictionary] $Map, [string[]] $Allowed, [string[]] $Required = @()) {
    foreach ($key in $Map.Keys) { if ($key -cnotin $Allowed) { throw 'Unknown request field.' } }
    foreach ($key in $Required) { if (-not $Map.Contains($key)) { throw 'Required request field is missing.' } }
}
function Assert-LabString($Value, [int] $Maximum) {
    if ($Value -isnot [string] -or $Value.Length -eq 0 -or $Value.Length -gt $Maximum -or $Value.Contains([char]0)) {
        throw 'Invalid string field.'
    }
}
function ConvertTo-LabRequest([System.Collections.IDictionary] $Request, [string] $FileId) {
    Assert-LabKeys $Request @('id', 'action', 'timeoutSeconds', 'args') @('id', 'action', 'args')
    if ($Request.id -isnot [string] -or $Request.id -cne $FileId) { throw 'Request ID does not match its canonical filename.' }
    $actions = @('status', 'start', 'stop', 'save', 'checkpoint', 'restore', 'guestInvoke', 'copyToGuest', 'copyFromGuest', 'keyboard', 'signInGuest', 'thumbnail', 'thumbnailInfo', 'quit')
    if ($Request.action -isnot [string] -or $Request.action -cnotin $actions) { throw 'Unknown action.' }
    if ($Request.args -isnot [System.Collections.IDictionary]) { throw 'args must be an object.' }
    $timeout = 60
    if ($Request.Contains('timeoutSeconds')) {
        if ($Request.timeoutSeconds -isnot [long] -and $Request.timeoutSeconds -isnot [int]) { throw 'timeoutSeconds must be an integer.' }
        $timeout = [int] $Request.timeoutSeconds
        if ($timeout -lt 1 -or $timeout -gt 600) { throw 'timeoutSeconds must be between 1 and 600.' }
    }
    if ($Request.action -cin @('guestInvoke', 'copyToGuest', 'copyFromGuest') -and $timeout -lt 10) {
        throw 'Guest action timeoutSeconds must be at least 10.'
    }
    $a = $Request.args
    switch -CaseSensitive ($Request.action) {
        'restore' {
            Assert-LabKeys $a @('checkpointRequestId') @('checkpointRequestId')
            Assert-LabString $a.checkpointRequestId 36
            if ($a.checkpointRequestId -cnotmatch '^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$') { throw 'Invalid checkpoint request ID.' }
        }
        'guestInvoke' {
            Assert-LabKeys $a @('script') @('script')
            Assert-LabString $a.script 65536
        }
        { $_ -cin @('copyToGuest', 'copyFromGuest') } {
            Assert-LabKeys $a @('hostFile', 'guestPath') @('hostFile', 'guestPath')
            Assert-LabString $a.hostFile 120
            Assert-LabLeaf $a.hostFile
            Assert-LabString $a.guestPath 1024
            if ($a.guestPath -notmatch '^[A-Za-z]:[\\/]' -or $a.guestPath.Substring(2).Contains(':')) { throw 'Guest file paths must be absolute drive paths.' }
        }
        'keyboard' {
            Assert-LabKeys $a @('kind', 'key', 'modifiers', 'text') @('kind')
            if ($a.kind -cnotin @('Key', 'Chord', 'Text', 'CtrlAltDel')) { throw 'Unknown keyboard operation.' }
            $keys = @('Enter', 'Esc', 'Tab', 'Backspace', 'Delete', 'Space', 'Left', 'Up', 'Right', 'Down', 'Home', 'End', 'PageUp', 'PageDown', 'Insert') +
                @(1..24 | ForEach-Object { "F$_" }) + @([char[]]'ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789' | ForEach-Object { [string] $_ })
            switch -CaseSensitive ($a.kind) {
                'Key' { Assert-LabKeys $a @('kind', 'key') @('key'); if ($a.key -cnotin $keys) { throw 'Unsupported key.' } }
                'Chord' {
                    Assert-LabKeys $a @('kind', 'key', 'modifiers') @('key', 'modifiers')
                    if ($a.key -cnotin $keys -or $a.modifiers -isnot [array] -or $a.modifiers.Count -lt 1 -or $a.modifiers.Count -gt 4) { throw 'Invalid chord.' }
                    if (@($a.modifiers | Select-Object -Unique).Count -ne $a.modifiers.Count) { throw 'Repeated chord modifier.' }
                    foreach ($modifier in $a.modifiers) { if ($modifier -cnotin @('Ctrl', 'Alt', 'Shift', 'Win')) { throw 'Unsupported modifier.' } }
                }
                'Text' { Assert-LabKeys $a @('kind', 'text') @('text'); Assert-LabString $a.text 256 }
                'CtrlAltDel' { Assert-LabKeys $a @('kind') }
            }
        }
        { $_ -cin @('thumbnail', 'thumbnailInfo') } {
            Assert-LabKeys $a @('width', 'height')
            foreach ($key in @('width', 'height')) {
                if ($a.Contains($key) -and ($a[$key] -isnot [long] -and $a[$key] -isnot [int])) { throw 'Thumbnail dimensions must be integers.' }
            }
            $width = if ($a.Contains('width')) { [int] $a.width } else { 320 }
            $height = if ($a.Contains('height')) { [int] $a.height } else { 240 }
            if ($width -lt 80 -or $width -gt 1024 -or $height -lt 60 -or $height -gt 768) { throw 'Thumbnail dimensions are outside bounds.' }
            $a = @{ width = $width; height = $height }
        }
        default { Assert-LabKeys $a @() }
    }
    return @{ id = $FileId; action = $Request.action; timeoutSeconds = $timeout; args = $a }
}

# Directory handles deny delete sharing, pinning every ancestor against rename
# or replacement. Leaf opens reject reparse points and hardlinks. This is needed
# because the inbox and transfer directory are intentionally writable by the user.
if (-not ('AnyRemoteLabFiles' -as [type])) {
    Add-Type -TypeDefinition @'
using System;
using System.IO;
using System.Text;
using System.Diagnostics;
using System.Threading.Tasks;
using System.Runtime.InteropServices;
using Microsoft.Win32.SafeHandles;
public static class AnyRemoteLabFiles {
    [StructLayout(LayoutKind.Sequential)] struct Info {
        public uint Attributes; public System.Runtime.InteropServices.ComTypes.FILETIME Creation, Access, Write;
        public uint Volume, SizeHigh, SizeLow, Links, IndexHigh, IndexLow;
    }
    [DllImport("kernel32.dll", CharSet=CharSet.Unicode, SetLastError=true)]
    static extern SafeFileHandle CreateFileW(string p, uint access, uint share, IntPtr security, uint disposition, uint flags, IntPtr template);
    [DllImport("kernel32.dll", SetLastError=true)] static extern bool GetFileInformationByHandle(SafeFileHandle h, out Info i);
    [DllImport("kernel32.dll", CharSet=CharSet.Unicode, SetLastError=true)] static extern uint GetFinalPathNameByHandleW(SafeFileHandle h, StringBuilder path, uint length, uint flags);
    static SafeFileHandle Open(string p, uint access, uint share, uint disposition, uint flags) {
        var h = CreateFileW(p, access, share, IntPtr.Zero, disposition, flags, IntPtr.Zero);
        if (h.IsInvalid) { h.Dispose(); throw new IOException("Safe file open failed", Marshal.GetLastWin32Error()); }
        return h;
    }
    static Info Check(SafeFileHandle h, string expected, bool directory) {
        if (!GetFileInformationByHandle(h, out var info)) throw new IOException("File metadata unavailable");
        if ((info.Attributes & 0x400) != 0 || ((info.Attributes & 0x10) != 0) != directory || (!directory && info.Links != 1))
            throw new IOException("Reparse point, hardlink, or wrong file type rejected");
        var b = new StringBuilder(32768);
        var n = GetFinalPathNameByHandleW(h, b, (uint)b.Capacity, 0);
        if (n == 0 || n >= b.Capacity) throw new IOException("Final file path unavailable");
        var actual = b.ToString(); if (actual.StartsWith(@"\\?\")) actual = actual.Substring(4);
        if (!String.Equals(actual.TrimEnd('\\'), Path.GetFullPath(expected).TrimEnd('\\'), StringComparison.OrdinalIgnoreCase))
            throw new IOException("Final file path mismatch");
        return info;
    }
    public static SafeFileHandle PinDirectory(string p) {
        var h = Open(p, 0x80, 3, 3, 0x02200000);
        try { Check(h, p, true); return h; } catch { h.Dispose(); throw; }
    }
    public static SafeFileHandle AcquireControllerLock(string p) {
        var h = Open(p, 0x80000000, 0, 4, 0x00200000);
        try { Check(h, p, false); return h; } catch { h.Dispose(); throw; }
    }
    public static SafeFileHandle PinScript(string p) {
        var h = Open(p, 0x80000000, 1, 3, 0x00200000);
        try { Check(h, p, false); return h; } catch { h.Dispose(); throw; }
    }
    public static byte[] Read(string p, int limit) {
        using (var h = Open(p, 0x80000000, 1, 3, 0x00200000)) {
            var i = Check(h, p, false); long length = ((long)i.SizeHigh << 32) | i.SizeLow;
            if (length > limit) throw new IOException("File exceeds limit");
            using (var s = new FileStream(h, FileAccess.Read)) {
                var data = new byte[(int)length]; int at = 0, count;
                while (at < data.Length && (count = s.Read(data, at, data.Length - at)) != 0) at += count;
                if (at != data.Length) throw new IOException("Short file read"); return data;
            }
        }
    }
    public static void WriteNew(string p, byte[] data) {
        using (var h = Open(p, 0x40000000, 0, 1, 0x00200000)) {
            Check(h, p, false);
            using (var s = new FileStream(h, FileAccess.Write)) { s.Write(data, 0, data.Length); s.Flush(true); }
        }
    }
    public static byte[] Bitmap(byte[] rgb565, int width, int height) {
        if (rgb565.Length != width * height * 2) throw new IOException("Unexpected RGB565 thumbnail size");
        int stride = (width * 3 + 3) & ~3;
        using (var memory = new MemoryStream()) using (var writer = new BinaryWriter(memory)) {
            writer.Write((ushort)0x4d42); writer.Write(54 + stride * height); writer.Write(0); writer.Write(54);
            writer.Write(40); writer.Write(width); writer.Write(-height); writer.Write((ushort)1); writer.Write((ushort)24);
            writer.Write(0); writer.Write(stride * height); writer.Write(0); writer.Write(0); writer.Write(0); writer.Write(0);
            for (int y = 0; y < height; y++) {
                for (int x = 0; x < width; x++) { int at = (y * width + x) * 2; int value = rgb565[at] | (rgb565[at+1] << 8);
                    writer.Write((byte)((value & 31) * 255 / 31)); writer.Write((byte)(((value >> 5) & 63) * 255 / 63)); writer.Write((byte)(((value >> 11) & 31) * 255 / 31)); }
                for (int p = width * 3; p < stride; p++) writer.Write((byte)0);
            }
            return memory.ToArray();
        }
    }
}
public sealed class AnyRemoteLabChildResult {
    public bool TimedOut, ExitConfirmed, IoCompleted, IoFailed, OutputExceeded, KillAttempted;
    public int ProcessId, ExitCode;
    public string Output;
}
public static class AnyRemoteLabChild {
    sealed class TextResult { public string Text; public bool Exceeded; }
    static async Task<TextResult> ReadBounded(System.IO.StreamReader reader, int maximum, bool retain) {
        var buffer = new char[4096]; var text = new StringBuilder(); int total = 0, count; bool exceeded = false;
        while ((count = await reader.ReadAsync(buffer, 0, buffer.Length).ConfigureAwait(false)) != 0) {
            int remaining = Math.Max(0, maximum - total);
            if (retain && remaining > 0) text.Append(buffer, 0, Math.Min(remaining, count));
            if (count > remaining) exceeded = true;
            total = Math.Min(maximum, total + count);
        }
        return new TextResult { Text = text.ToString(), Exceeded = exceeded };
    }
    static async Task WriteInput(Process process, string input) {
        try {
            await process.StandardInput.WriteAsync(input).ConfigureAwait(false);
            await process.StandardInput.FlushAsync().ConfigureAwait(false);
        } finally { process.StandardInput.Close(); }
    }
    public static AnyRemoteLabChildResult Run(string executable, string[] arguments, string input, int timeoutMilliseconds) {
        if (timeoutMilliseconds < 1 || timeoutMilliseconds > 595000) throw new ArgumentOutOfRangeException(nameof(timeoutMilliseconds));
        var result = new AnyRemoteLabChildResult();
        using (var process = new Process()) {
            process.StartInfo = new ProcessStartInfo(executable) {
                UseShellExecute = false, CreateNoWindow = true, RedirectStandardInput = true,
                RedirectStandardOutput = true, RedirectStandardError = true
            };
            foreach (var argument in arguments) process.StartInfo.ArgumentList.Add(argument);
            if (!process.Start()) throw new IOException("Guest worker process was not started");
            result.ProcessId = process.Id;
            var stdout = ReadBounded(process.StandardOutput, 8388608, true);
            var stderr = ReadBounded(process.StandardError, 65536, false);
            var stdin = WriteInput(process, input);
            try {
                result.TimedOut = !process.WaitForExit(timeoutMilliseconds);
                if (result.TimedOut) {
                    result.KillAttempted = true;
                    try { process.Kill(true); } catch (InvalidOperationException) { } catch (System.ComponentModel.Win32Exception) { }
                    result.ExitConfirmed = process.WaitForExit(2000);
                } else { result.ExitConfirmed = true; }
                if (result.ExitConfirmed) {
                    result.ExitCode = process.ExitCode;
                    try { result.IoCompleted = Task.WaitAll(new Task[] { stdout, stderr, stdin }, 1000); }
                    catch (AggregateException) { result.IoCompleted = stdout.IsCompleted && stderr.IsCompleted && stdin.IsCompleted; }
                    result.IoFailed = stdout.IsFaulted || stderr.IsFaulted || stdin.IsFaulted;
                    if (stdout.Status == TaskStatus.RanToCompletion) { result.Output = stdout.Result.Text; result.OutputExceeded = stdout.Result.Exceeded; }
                }
            } finally {
                if (!result.ExitConfirmed) {
                    result.KillAttempted = true;
                    try { process.Kill(true); } catch (InvalidOperationException) { } catch (System.ComponentModel.Win32Exception) { }
                }
                // Closing our pipe ends unblocks local reader/writer tasks. No
                // Stop-Job or remoting disconnect is awaited in this process.
                try { process.StandardInput.BaseStream.Dispose(); } catch { }
                try { process.StandardOutput.BaseStream.Dispose(); } catch { }
                try { process.StandardError.BaseStream.Dispose(); } catch { }
            }
        }
        return result;
    }
}
'@
}

$LabRoot = Get-LabPath $LabRoot
$ExchangeDirectory = Get-LabPath $ExchangeDirectory
Assert-LabDescendant $ExchangeDirectory $LabRoot
$pins = [Collections.Generic.List[IDisposable]]::new()
$pinned = [Collections.Generic.HashSet[string]]::new([StringComparer]::OrdinalIgnoreCase)
function Add-LabDirectoryPins([string] $Path) {
    $ancestors = [Collections.Generic.Stack[string]]::new()
    $current = $Path
    while ($current) {
        $ancestors.Push($current)
        $current = [IO.Path]::GetDirectoryName($current)
    }
    while ($ancestors.Count -gt 0) {
        $part = $ancestors.Pop()
        if ($pinned.Add($part)) { $pins.Add([AnyRemoteLabFiles]::PinDirectory($part)) }
    }
}
function Write-LabJson([string] $Path, $Value, [bool] $Replace = $false) {
    $temporary = $Path + '.' + [Guid]::NewGuid().ToString('N') + '.tmp'
    $bytes = [Text.Encoding]::UTF8.GetBytes(($Value | ConvertTo-Json -Depth 20 -Compress))
    [AnyRemoteLabFiles]::WriteNew($temporary, $bytes)
    try { [IO.File]::Move($temporary, $Path, $Replace) }
    finally { if ([IO.File]::Exists($temporary)) { [IO.File]::Delete($temporary) } }
}

# The worker is a literal host script. No request can supply host code, a host
# command name, a VM identifier, a checkpoint ID, or an arbitrary host path.
$workerBody = {
    param($Commands, $Replies, $Binding)
    Set-StrictMode -Version Latest
    $ErrorActionPreference = 'Stop'
    $script:session = $null
    $checkpoints = @{}
    function Get-FixedVm {
        $vm = Get-VM -Id $Binding.vmId -ErrorAction Stop
        foreach ($path in @($vm.Path, $vm.SnapshotFileLocation)) {
            $full = [IO.Path]::GetFullPath($path).TrimEnd('\')
            if ($full -ne $Binding.labRoot -and -not $full.StartsWith($Binding.labRoot + '\', [StringComparison]::OrdinalIgnoreCase)) { throw 'VM storage is outside lab root.' }
        }
        foreach ($drive in @(Get-VMHardDiskDrive -VM $vm -ErrorAction Stop)) {
            if ($drive.Path -and -not [IO.Path]::GetFullPath($drive.Path).StartsWith($Binding.labRoot + '\', [StringComparison]::OrdinalIgnoreCase)) { throw 'VM disk is outside lab root.' }
        }
        return $vm
    }
    function Close-GuestSession {
        if ($script:session) { Remove-PSSession -Session $script:session -ErrorAction SilentlyContinue; $script:session = $null }
    }
    function Get-GuestSession {
        if (-not $Binding.credential) { throw 'Guest credential is not available.' }
        if ($script:session -and $script:session.State -ne 'Opened') { Close-GuestSession }
        if (-not $script:session) { $script:session = New-PSSession -VMId $Binding.vmId -Credential $Binding.credential -ErrorAction Stop }
        return $script:session
    }
    function Get-VmCim {
        $items = @(Get-CimInstance -Namespace root/virtualization/v2 -ClassName Msvm_ComputerSystem -Filter ("Name='" + $Binding.vmId.ToString() + "'") -OperationTimeoutSec 10)
        if ($items.Count -ne 1) { throw 'Fixed VM CIM identity is unavailable.' }
        return $items[0]
    }
    function Invoke-KeyMethod($Keyboard, [string] $Method, [hashtable] $Arguments = @{}) {
        $result = Invoke-CimMethod -InputObject $Keyboard -MethodName $Method -Arguments $Arguments -OperationTimeoutSec 5 -ErrorAction Stop
        if ($result.ReturnValue -ne 0) { throw 'Keyboard provider did not report synchronous success.' }
    }
    function Get-FixedKeyboard {
        $keyboards = @(Get-CimAssociatedInstance -InputObject (Get-VmCim) -Association Msvm_SystemDevice -ResultClassName Msvm_Keyboard -OperationTimeoutSec 10)
        if ($keyboards.Count -ne 1 -or $keyboards[0].SystemName -ne $Binding.vmId.ToString()) { throw 'Fixed VM keyboard binding is unavailable.' }
        return $keyboards[0]
    }
    function Get-KeyCode([string] $Key) {
        $map = @{ Enter=13; Esc=27; Tab=9; Backspace=8; Delete=46; Space=32; Left=37; Up=38; Right=39; Down=40; Home=36; End=35; PageUp=33; PageDown=34; Insert=45; Ctrl=162; Alt=164; Shift=160; Win=91 }
        if ($map.ContainsKey($Key)) { return [uint32] $map[$Key] }
        if ($Key -match '^F([0-9]+)$') { return [uint32] (111 + [int] $Matches[1]) }
        return [uint32] [char] $Key
    }
    try {
        Import-Module Hyper-V -ErrorAction Stop
        foreach ($request in $Commands.GetConsumingEnumerable()) {
            $phase='validate_vm'
            $diagnostic=@{}
            try {
                if ($request.action -ceq 'quit') { Close-GuestSession; $Replies.Add(@{ ok=$true; result=@{ stopped=$true } }); break }
                $vm = Get-FixedVm
                $a = $request.args
                $result = @{}
                $phase=$request.action
                switch -CaseSensitive ($request.action) {
                    'status' {
                        $result = @{ vmId=$vm.Id.ToString(); name=$vm.Name; state=$vm.State.ToString(); status=[string]$vm.Status; path=$vm.Path;
                            generation=$vm.Generation; guestCredentialAvailable=[bool]$Binding.credential; controllerRunId=$Binding.runId }
                    }
                    'start' { Start-VM -VM $vm -Confirm:$false -ErrorAction Stop; $result=@{ requested='start' } }
                    # stop is an explicit hard power-off of this disposable lab VM.
                    'stop' { Close-GuestSession; Stop-VM -VM $vm -TurnOff -Force -Confirm:$false -ErrorAction Stop; $result=@{ requested='power_off' } }
                    'save' { Close-GuestSession; Save-VM -VM $vm -Confirm:$false -ErrorAction Stop; $result=@{ requested='save' } }
                    'checkpoint' {
                        $snapshot = Checkpoint-VM -VM $vm -SnapshotName ('AnyRemoteLab-' + $Binding.runId + '-' + $request.id) -Passthru -Confirm:$false -ErrorAction Stop
                        $checkpoints[$request.id] = $snapshot.Id
                        $result = @{ checkpointRequestId=$request.id; checkpointId=$snapshot.Id.ToString(); name=$snapshot.Name }
                    }
                    'restore' {
                        if (-not $checkpoints.ContainsKey($a.checkpointRequestId)) { throw 'Only checkpoints created in this controller run can be restored.' }
                        $snapshot = Get-VMSnapshot -Id $checkpoints[$a.checkpointRequestId] -ErrorAction Stop
                        if ($snapshot.VMId -ne $Binding.vmId) { throw 'Checkpoint VM binding changed.' }
                        Close-GuestSession
                        Restore-VMSnapshot -VMSnapshot $snapshot -Confirm:$false -ErrorAction Stop
                        $result = @{ restoredCheckpointRequestId=$a.checkpointRequestId; checkpointId=$snapshot.Id.ToString() }
                    }
                    'guestInvoke' {
                        # Parsing AND executing request text happen in the guest.
                        $result = Invoke-Command -Session (Get-GuestSession) -ScriptBlock {
                            param([string] $Text)
                            $ErrorActionPreference = 'Stop'
                            $capture = [Text.StringBuilder]::new()
                            $truncated = $false
                            & ([scriptblock]::Create($Text)) 2>&1 | ForEach-Object {
                                if ($capture.Length -lt 1048576) {
                                    $line = [string] $_
                                    $remaining = 1048576 - $capture.Length
                                    if ($line.Length -gt $remaining) { $line=$line.Substring(0,$remaining); $truncated=$true }
                                    [void] $capture.AppendLine($line)
                                } else { $truncated=$true }
                            }
                            @{ output=$capture.ToString(); truncated=$truncated; computerName=$env:COMPUTERNAME }
                        } -ArgumentList $a.script -ErrorAction Stop
                    }
                    'copyToGuest' {
                        $bytes = [AnyRemoteLabFiles]::Read([IO.Path]::Combine($Binding.files, $a.hostFile), 67108864)
                        $hash = [Convert]::ToHexString([Security.Cryptography.SHA256]::HashData($bytes))
                        $guestSession = Get-GuestSession
                        $partial = $a.guestPath + '.anyremote-' + $request.id + '.partial'
                        $created = $false
                        try {
                            Invoke-Command -Session $guestSession -ScriptBlock {
                                param([string] $Path, [string] $Destination)
                                if ([IO.File]::Exists($Destination)) { throw 'Guest destination already exists.' }
                                [IO.File]::Open($Path,[IO.FileMode]::CreateNew,[IO.FileAccess]::Write,[IO.FileShare]::None).Dispose()
                            } -ArgumentList $partial,$a.guestPath -ErrorAction Stop
                            $created = $true
                            for ($offset=0; $offset -lt $bytes.Length; $offset += 1048576) {
                                $count=[Math]::Min(1048576,$bytes.Length-$offset)
                                $chunk=[byte[]]::new($count)
                                [Array]::Copy($bytes,$offset,$chunk,0,$count)
                                Invoke-Command -Session $guestSession -ScriptBlock {
                                    param([string] $Path, [long] $Offset, [byte[]] $Data)
                                    if ($Data.Length -gt 1048576 -or $Offset+$Data.Length -gt 67108864) { throw 'Invalid chunk size.' }
                                    $stream=[IO.File]::Open($Path,[IO.FileMode]::Open,[IO.FileAccess]::Write,[IO.FileShare]::None)
                                    try {
                                        if ($stream.Length -ne $Offset) { throw 'Guest chunk offset mismatch.' }
                                        $stream.Position=$Offset; $stream.Write($Data,0,$Data.Length)
                                    } finally { $stream.Dispose() }
                                } -ArgumentList $partial,$offset,$chunk -ErrorAction Stop
                            }
                            $remote = Invoke-Command -Session $guestSession -ScriptBlock {
                                param([string] $Path, [string] $Destination, [long] $Length, [string] $ExpectedHash)
                                $stream=[IO.File]::Open($Path,[IO.FileMode]::Open,[IO.FileAccess]::Read,[IO.FileShare]::Read)
                                $sha=[Security.Cryptography.SHA256]::Create()
                                try {
                                    if ($stream.Length -ne $Length) { throw 'Guest transfer length mismatch.' }
                                    $actual=([BitConverter]::ToString($sha.ComputeHash($stream))).Replace('-','')
                                    if ($actual -cne $ExpectedHash) { throw 'Guest transfer hash mismatch.' }
                                } finally { $sha.Dispose(); $stream.Dispose() }
                                [IO.File]::Move($Path,$Destination)
                                @{ bytes=$Length; sha256=$actual }
                            } -ArgumentList $partial,$a.guestPath,$bytes.Length,$hash -ErrorAction Stop
                            $created=$false
                            if ($remote.sha256 -cne $hash) { throw 'Guest transfer hash mismatch.' }
                        } finally {
                            if ($created -and $guestSession.State -eq 'Opened') {
                                try { Invoke-Command -Session $guestSession -ScriptBlock { param($Path) [IO.File]::Delete($Path) } -ArgumentList $partial -ErrorAction Stop } catch { }
                            }
                        }
                        $result = @{ bytes=$bytes.Length; sha256=$hash; hostFile=$a.hostFile }
                    }
                    'copyFromGuest' {
                        $guestSession = Get-GuestSession
                        $metadata = Invoke-Command -Session $guestSession -ScriptBlock {
                            param([string] $Path)
                            $stream = [IO.File]::Open($Path, [IO.FileMode]::Open, [IO.FileAccess]::Read, [IO.FileShare]::Read)
                            $sha=[Security.Cryptography.SHA256]::Create()
                            try {
                                if ($stream.Length -gt 67108864) { throw 'Guest transfer exceeds 64 MiB.' }
                                @{ length=$stream.Length; sha256=([BitConverter]::ToString($sha.ComputeHash($stream))).Replace('-','') }
                            } finally { $sha.Dispose(); $stream.Dispose() }
                        } -ArgumentList $a.guestPath -ErrorAction Stop
                        if ($metadata.length -lt 0 -or $metadata.length -gt 67108864) { throw 'Guest transfer exceeds limit.' }
                        $bytes = [byte[]]::new([int]$metadata.length)
                        for ($offset=0; $offset -lt $bytes.Length; $offset += 1048576) {
                            $count=[Math]::Min(1048576,$bytes.Length-$offset)
                            $remote = Invoke-Command -Session $guestSession -ScriptBlock {
                                param([string] $Path, [long] $Offset, [int] $Count, [long] $Length)
                                if ($Count -lt 1 -or $Count -gt 1048576) { throw 'Invalid guest read size.' }
                                $stream=[IO.File]::Open($Path,[IO.FileMode]::Open,[IO.FileAccess]::Read,[IO.FileShare]::Read)
                                try {
                                    if ($stream.Length -ne $Length) { throw 'Guest file changed length.' }
                                    $stream.Position=$Offset; $data=[byte[]]::new($Count); $at=0
                                    while ($at -lt $Count) { $n=$stream.Read($data,$at,$Count-$at); if ($n -eq 0) { throw 'Short guest file read.' }; $at += $n }
                                    @{ bytes=$data }
                                } finally { $stream.Dispose() }
                            } -ArgumentList $a.guestPath,$offset,$count,$bytes.Length -ErrorAction Stop
                            $chunk=[byte[]]$remote.bytes
                            if ($chunk.Length -ne $count) { throw 'Guest read returned an unexpected size.' }
                            [Array]::Copy($chunk,0,$bytes,$offset,$count)
                        }
                        $hash=[Convert]::ToHexString([Security.Cryptography.SHA256]::HashData($bytes))
                        if ($hash -cne $metadata.sha256) { throw 'Guest source changed or transfer hash mismatch.' }
                        [AnyRemoteLabFiles]::WriteNew([IO.Path]::Combine($Binding.files, $a.hostFile), $bytes)
                        $result = @{ bytes=$bytes.Length; sha256=$hash; hostFile=$a.hostFile }
                    }
                    'keyboard' {
                        $keyboard = Get-FixedKeyboard
                        switch -CaseSensitive ($a.kind) {
                            'Key' { Invoke-KeyMethod $keyboard 'TypeKey' @{ keyCode=(Get-KeyCode $a.key) } }
                            'Text' { Invoke-KeyMethod $keyboard 'TypeText' @{ asciiText=$a.text } }
                            'CtrlAltDel' { Invoke-KeyMethod $keyboard 'TypeCtrlAltDel' }
                            'Chord' {
                                $pressed = [Collections.Generic.List[uint32]]::new()
                                try {
                                    foreach ($modifier in $a.modifiers) { $code=Get-KeyCode $modifier; $pressed.Add($code); Invoke-KeyMethod $keyboard 'PressKey' @{ keyCode=$code } }
                                    Invoke-KeyMethod $keyboard 'TypeKey' @{ keyCode=(Get-KeyCode $a.key) }
                                } finally {
                                    $releaseFailed=$false
                                    for ($i=$pressed.Count-1; $i -ge 0; $i--) { try { Invoke-KeyMethod $keyboard 'ReleaseKey' @{ keyCode=$pressed[$i] } } catch { $releaseFailed=$true } }
                                    if ($releaseFailed) { throw 'A modifier release was not confirmed; inspect the VM before more input.' }
                                }
                            }
                        }
                        $result = @{ kind=$a.kind; providerReportedSuccess=$true }
                    }
                    'signInGuest' {
                        # The operator must first inspect the fixed VM thumbnail
                        # and confirm the lab account's empty password field has
                        # focus. This action never selects an account or field.
                        if (-not $Binding.credential -or $vm.State.ToString() -ne 'Running') { throw 'Guest sign-in is not available.' }
                        if ($Binding.credential.Password.Length -lt 1 -or $Binding.credential.Password.Length -gt 256) { throw 'Guest password cannot be typed in one bounded request.' }
                        $keyboard = Get-FixedKeyboard
                        $passwordPointer=[IntPtr]::Zero
                        $passwordText=$null
                        $keyArguments=$null
                        try {
                            $passwordPointer=[Runtime.InteropServices.Marshal]::SecureStringToBSTR($Binding.credential.Password)
                            $passwordText=[Runtime.InteropServices.Marshal]::PtrToStringBSTR($passwordPointer)
                            $keyArguments=@{ asciiText=$passwordText }
                            Invoke-KeyMethod $keyboard 'TypeText' $keyArguments
                            Invoke-KeyMethod $keyboard 'TypeKey' @{ keyCode=[uint32]13 }
                        } finally {
                            if ($keyArguments) { $keyArguments.Clear() }
                            $passwordText=$null
                            if ($passwordPointer -ne [IntPtr]::Zero) { [Runtime.InteropServices.Marshal]::ZeroFreeBSTR($passwordPointer) }
                        }
                        # The managed text required by WMI cannot be explicitly
                        # zeroed; it is no longer retained by this action.
                        $result=@{ passwordSubmitted=$true; providerReportedSuccess=$true; authenticationVerified=$false }
                    }
                    { $_ -cin @('thumbnail', 'thumbnailInfo') } {
                        $phase='thumbnail_settings'
                        $settings = @(Get-CimAssociatedInstance -InputObject (Get-VmCim) -Association Msvm_SettingsDefineState -ResultClassName Msvm_VirtualSystemSettingData -OperationTimeoutSec 10)
                        if ($settings.Count -ne 1) { throw 'Current VM settings are ambiguous.' }
                        $phase='thumbnail_service'
                        $management = Get-CimInstance -Namespace root/virtualization/v2 -ClassName Msvm_VirtualSystemManagementService -OperationTimeoutSec 10
                        $phase='thumbnail_cim_call'
                        $image = Invoke-CimMethod -InputObject $management -MethodName GetVirtualSystemThumbnailImage -Arguments @{
                            TargetSystem=$settings[0]; WidthPixels=[uint16]$a.width; HeightPixels=[uint16]$a.height
                        } -OperationTimeoutSec 10 -ErrorAction Stop
                        $diagnostic=@{ width=$a.width; height=$a.height; providerReturnValue=$image.ReturnValue;
                            expectedRgb565Bytes=([long]$a.width*$a.height*2); bitmapProduced=$false }
                        if ($image.ReturnValue -ne 0) { throw 'Thumbnail provider did not report synchronous success.' }
                        $phase='thumbnail_data'
                        $sourceData=$image.ImageData
                        $diagnostic.imageDataType=if ($null -eq $sourceData) { 'null' } else { $sourceData.GetType().FullName }
                        if ($null -eq $sourceData) { throw 'Thumbnail provider returned no image data.' }
                        $imageBytes=[byte[]]$sourceData
                        $diagnostic.byteLength=$imageBytes.Length
                        if ($imageBytes.Length -gt 16777216) { throw 'Thumbnail raw data exceeds the 16 MiB limit.' }
                        $phase='thumbnail_raw_write'
                        $rawName=$request.id + '.raw'
                        [AnyRemoteLabFiles]::WriteNew([IO.Path]::Combine($Binding.files,$rawName),$imageBytes)
                        $diagnostic.rawFile=$rawName
                        $diagnostic.rawSha256=[Convert]::ToHexString([Security.Cryptography.SHA256]::HashData($imageBytes))
                        if ($request.action -ceq 'thumbnailInfo') { $result=$diagnostic; break }
                        $name='thumbnail-' + $request.id + '.bmp'
                        $phase='thumbnail_bitmap_convert'
                        $bitmap=[AnyRemoteLabFiles]::Bitmap($imageBytes,$a.width,$a.height)
                        $phase='thumbnail_bitmap_write'
                        [AnyRemoteLabFiles]::WriteNew([IO.Path]::Combine($Binding.files,$name),$bitmap)
                        $result=$diagnostic
                        $result.hostFile=$name; $result.format='BMP24_from_RGB565'; $result.bytes=$bitmap.Length; $result.bitmapProduced=$true
                    }
                }
                $Replies.Add(@{ ok=$true; result=$result })
            } catch {
                $failure=@{ code='operation_failed'; phase=$phase; exceptionType=$_.Exception.GetType().FullName; hresult=$_.Exception.HResult }
                # Only these host actions can emit message/inner diagnostics.
                # Guest code, file transfers, keyboard, and cached credentials
                # can carry secrets and always retain their generic error shape.
                if ($request.action -cin @('status','start','stop','save','checkpoint','restore','thumbnail','thumbnailInfo','quit')) {
                    $chain=[Collections.Generic.List[object]]::new()
                    $exception=$_.Exception
                    while ($exception -and $chain.Count -lt 5) {
                        $message=[string]$exception.Message
                        if ($message.Length -gt 2048) { $message=$message.Substring(0,2048) }
                        $chain.Add(@{ type=$exception.GetType().FullName; hresult=$exception.HResult; message=$message })
                        $exception=$exception.InnerException
                    }
                    $failure.exceptions=$chain.ToArray()
                }
                $reply=@{ ok=$false; error=$failure; outcome='not_confirmed' }
                if ($diagnostic.Count -gt 0) { $reply.result=$diagnostic }
                $Replies.Add($reply)
            }
        }
    } catch { $Replies.Add(@{ ok=$false; error=@{ code='worker_failed'; exceptionType=$_.Exception.GetType().FullName; hresult=$_.Exception.HResult } }) }
    finally { if (-not $Binding.guestProcess) { Close-GuestSession } }
}

if ($GuestWorkerProcess) {
    # Private fixed-script entry point. The parent pins this source against
    # writes/rename for its whole lifetime; no request selects a host script.
    $exitCode = 1
    try {
        if ($WorkerSourceSha256 -cnotmatch '^[0-9a-f]{64}$' -or
            (Get-FileHash -LiteralPath $PSCommandPath -Algorithm SHA256).Hash.ToLowerInvariant() -cne $WorkerSourceSha256) {
            throw 'Guest worker source identity mismatch.'
        }
        $inputBuffer = [char[]]::new(4096)
        $inputText = [Text.StringBuilder]::new()
        while (($inputCount = [Console]::In.Read($inputBuffer, 0, $inputBuffer.Length)) -gt 0) {
            if ($inputText.Length + $inputCount -gt 524288) { throw 'Guest worker envelope exceeds limit.' }
            $null = $inputText.Append($inputBuffer, 0, $inputCount)
        }
        $encoded = $inputText.ToString()
        $null = $inputText.Clear()
        $envelope = $encoded | ConvertFrom-Json -AsHashtable -Depth 16
        Assert-LabKeys $envelope @('request','userName','protectedPassword','runId') @('request','userName','protectedPassword','runId')
        Assert-LabString $envelope.userName 256
        Assert-LabString $envelope.protectedPassword 16384
        Assert-LabString $envelope.runId 36
        $privateRequest = ConvertTo-LabRequest $envelope.request $envelope.request.id
        if ($privateRequest.action -cnotin @('guestInvoke','copyToGuest','copyFromGuest')) { throw 'Guest worker action is not allowed.' }
        $privatePassword = ConvertTo-SecureString $envelope.protectedPassword
        $privateCredential = [PSCredential]::new($envelope.userName, $privatePassword)
        $encoded = $null; $envelope.protectedPassword = $null
        Add-LabDirectoryPins $LabRoot
        Add-LabDirectoryPins $ExchangeDirectory
        $privateFiles = Join-Path $ExchangeDirectory 'files'
        Add-LabDirectoryPins $privateFiles
        $privateCommands = [Collections.Concurrent.BlockingCollection[object]]::new()
        $privateReplies = [Collections.Concurrent.BlockingCollection[object]]::new()
        $privateCommands.Add($privateRequest)
        $privateCommands.CompleteAdding()
        $privateBinding = @{ vmId=$VmId; labRoot=$LabRoot; files=$privateFiles; credential=$privateCredential; runId=$envelope.runId; guestProcess=$true }
        & $workerBody $privateCommands $privateReplies $privateBinding *> $null
        $privateReply = $null
        if (-not $privateReplies.TryTake([ref]$privateReply)) { throw 'Guest worker produced no reply.' }
        $privateReply.requestId = $privateRequest.id
        [Console]::Out.Write(($privateReply | ConvertTo-Json -Depth 20 -Compress))
        [Console]::Out.Flush()
        $exitCode = 0
    } catch {
        # Never print remoting error text, request source, or credential data.
        [Console]::Out.Write('{"ok":false,"error":{"code":"guest_worker_failed"},"outcome":"unknown"}')
        [Console]::Out.Flush()
    } finally {
        # Process exit releases this one PSDirect transport. An explicit
        # Remove-PSSession can itself hang and is deliberately not awaited.
        [Environment]::Exit($exitCode)
    }
}

function Invoke-LabGuestProcess($Request, [double] $RemainingSeconds) {
    if ($script:GuestWorkersDisabled) { return @{ ok=$false; error=@{code='guest_worker_recovery_required'}; outcome='not_started' } }
    if (-not $GuestCredential) { return @{ ok=$false; error=@{code='guest_credential_unavailable'}; outcome='not_started' } }
    $limit = [Math]::Min([double]$Request.timeoutSeconds - 5, $RemainingSeconds - 5)
    if ($limit -le 0) { return @{ ok=$false; error=@{code='controller_deadline'}; outcome='not_started' } }
    $envelope = @{ request=$Request; userName=$GuestCredential.UserName;
        protectedPassword=(ConvertFrom-SecureString $GuestCredential.Password); runId=$runId }
    $childArguments = @('-NoLogo','-NoProfile','-NonInteractive','-ExecutionPolicy','Bypass','-File',$script:ControllerScriptPath,
        '-VmId',$VmId.ToString(),'-LabRoot',$LabRoot,'-ExchangeDirectory',$ExchangeDirectory,
        '-GuestWorkerProcess','-WorkerSourceSha256',$script:ControllerSourceSha256)
    Write-LabJson (Join-Path $outbox ($Request.id + '.guest-pending.json')) @{
        schema=1; id=$Request.id; action=$Request.action; runId=$runId; state='submitted_to_isolated_worker';
        utc=[DateTime]::UtcNow.ToString('o'); timeoutSeconds=$limit; outcome='unknown'; sessionScope='one_request'
    }
    $child = $null
    try {
        $child = [AnyRemoteLabChild]::Run($script:ControllerExecutable, $childArguments,
            ($envelope | ConvertTo-Json -Depth 16 -Compress), [int]($limit * 1000))
        if (-not $child.ExitConfirmed -or -not $child.IoCompleted) { $script:GuestWorkersDisabled = $true }
        $diagnostic = @{ processId=$child.ProcessId; timedOut=$child.TimedOut; exitConfirmed=$child.ExitConfirmed;
            ioCompleted=$child.IoCompleted; ioFailed=$child.IoFailed; killAttempted=$child.KillAttempted; sessionScope='one_request';
            guestWorkersDisabled=$script:GuestWorkersDisabled }
        if ($child.TimedOut -or -not $child.ExitConfirmed) {
            return @{ ok=$false; error=@{code='guest_deadline_exceeded'}; outcome='unknown'; result=@{worker=$diagnostic} }
        }
        if (-not $child.IoCompleted -or $child.IoFailed -or $child.ExitCode -ne 0 -or $child.OutputExceeded) {
            return @{ ok=$false; error=@{code='guest_worker_failed'}; outcome='unknown'; result=@{worker=$diagnostic} }
        }
        $reply = $child.Output | ConvertFrom-Json -AsHashtable -Depth 24
        if ($reply -isnot [System.Collections.IDictionary] -or -not $reply.Contains('requestId') -or $reply.requestId -cne $Request.id) {
            throw 'Guest worker response identity mismatch.'
        }
        if (-not $reply.Contains('result')) { $reply.result = @{} }
        $reply.result.worker = $diagnostic
        return $reply
    } catch {
        # A runner exception gives no confirmed child cleanup result. Refuse
        # additional guest workers rather than accumulate uncertain processes;
        # the separate host worker remains available for VM recovery actions.
        if ($null -eq $child) { $script:GuestWorkersDisabled = $true }
        return @{ ok=$false; error=@{code='guest_worker_failed'}; outcome='unknown';
            result=@{worker=@{guestWorkersDisabled=$script:GuestWorkersDisabled}} }
    } finally { $envelope.protectedPassword = $null }
}

$worker = $null
$script:GuestWorkersDisabled = $false
$script:ControllerExecutable = [Diagnostics.Process]::GetCurrentProcess().MainModule.FileName
$script:ControllerScriptPath = [IO.Path]::GetFullPath($PSCommandPath)
$runId = [Guid]::NewGuid().ToString('D')
$clock = [Diagnostics.Stopwatch]::StartNew()
$endUtc = [DateTime]::UtcNow.AddHours(8)
$commands = [Collections.Concurrent.BlockingCollection[object]]::new()
$replies = [Collections.Concurrent.BlockingCollection[object]]::new()
$state = 'starting'
$requestCount = 0
$seen = [Collections.Generic.HashSet[string]]::new([StringComparer]::Ordinal)
try {
    # LabRoot and Exchange are created/ACL'd by the approved bootstrap. No path
    # is automatically created outside this pre-existing fixed exchange.
    Add-LabDirectoryPins $LabRoot
    Add-LabDirectoryPins $ExchangeDirectory
    $pins.Add([AnyRemoteLabFiles]::PinScript($script:ControllerScriptPath))
    $script:ControllerSourceSha256 = (Get-FileHash -LiteralPath $script:ControllerScriptPath -Algorithm SHA256).Hash.ToLowerInvariant()
    $pins.Add([AnyRemoteLabFiles]::AcquireControllerLock((Join-Path $ExchangeDirectory 'controller.lock')))
    $inbox = Join-Path $ExchangeDirectory 'inbox'
    $outbox = Join-Path $ExchangeDirectory 'outbox'
    $files = Join-Path $ExchangeDirectory 'files'
    foreach ($directory in @($inbox, $outbox, $files)) {
        [void] [IO.Directory]::CreateDirectory($directory)
        Add-LabDirectoryPins $directory
    }
    $binding=@{ vmId=$VmId; labRoot=$LabRoot; files=$files; credential=$GuestCredential; runId=$runId; guestProcess=$false }
    $worker = Start-ThreadJob -ScriptBlock $workerBody -ArgumentList $commands,$replies,$binding
    function Invoke-LabWorker($Request) {
        if ($Request.action -cin @('guestInvoke','copyToGuest','copyFromGuest')) {
            return Invoke-LabGuestProcess $Request (28800 - $clock.Elapsed.TotalSeconds)
        }
        $commands.Add($Request)
        $started = $clock.Elapsed.TotalSeconds
        $limit = [Math]::Min([double]$Request.timeoutSeconds, 28800 - $started)
        while ($clock.Elapsed.TotalSeconds - $started -lt $limit) {
            $reply=$null
            if ($replies.TryTake([ref]$reply, 100)) { return $reply }
            if ($worker.State -in @('Failed', 'Stopped', 'Completed')) { return @{ ok=$false; error=@{code='worker_exited'}; outcome='unknown' } }
        }
        return @{ ok=$false; error=@{code='deadline_exceeded'}; outcome='unknown'; fatal=$true }
    }
    $initial=Invoke-LabWorker @{ id=$runId; action='status'; timeoutSeconds=60; args=@{} }
    if (-not $initial.ok) {
        Write-LabJson (Join-Path $ExchangeDirectory ('controller-start-failed-' + $runId + '.json')) @{
            schema=1; runId=$runId; vmId=$VmId.ToString(); utc=[DateTime]::UtcNow.ToString('o'); reply=$initial
        }
        throw 'Initial fixed-VM status failed; no requests were accepted.'
    }
    Write-LabJson (Join-Path $ExchangeDirectory 'controller-ready.json') @{
        schema=1; ready=$true; runId=$runId; pid=$PID; startedUtc=[DateTime]::UtcNow.ToString('o'); deadlineUtc=$endUtc.ToString('o');
        vmId=$VmId.ToString(); labRoot=$LabRoot; exchangeDirectory=$ExchangeDirectory; identity=$initial.result;
        actions=@('status','start','stop','save','checkpoint','restore','guestInvoke','copyToGuest','copyFromGuest','keyboard','signInGuest','thumbnail','thumbnailInfo','quit');
        stopMeans='hard_power_off'; maxFileBytes=67108864; checkpointScope='this_controller_run'; requestTimeoutMaximumSeconds=600;
        guestSessionScope='one_request'; guestTimeoutMinimumSeconds=10; guestTimeoutEndsController=$false;
        guestTimeoutOutcome='unknown_do_not_retry'; detachedGuestProcessLifetime='not_guaranteed_after_request'
    } $true
    $state='running'
    while ($clock.Elapsed.TotalSeconds -lt 28800 -and $requestCount -lt 10000) {
        $requests = @([IO.Directory]::EnumerateFiles($inbox, '*.json', [IO.SearchOption]::TopDirectoryOnly) | Select-Object -First 256)
        if ($requests.Count -eq 0) { Start-Sleep -Milliseconds 200; continue }
        foreach ($path in $requests) {
            if ($clock.Elapsed.TotalSeconds -ge 28800 -or $requestCount -ge 10000) { break }
            $id=[IO.Path]::GetFileNameWithoutExtension($path)
            if ($id -cnotmatch '^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$') { continue }
            if ($seen.Contains($id)) { continue }
            $claim=Join-Path $outbox ($id + '.accepted.json')
            if ([IO.File]::Exists($claim) -or [IO.File]::Exists((Join-Path $outbox ($id + '.json')))) { continue }
            [void] $seen.Add($id)
            $requestCount++
            $request=$null
            $action='invalid'
            $acceptedUtc=[DateTime]::UtcNow.ToString('o')
            try {
                $bytes=[AnyRemoteLabFiles]::Read($path,131072)
                $parsed=[Text.UTF8Encoding]::new($false,$true).GetString($bytes) | ConvertFrom-Json -AsHashtable -Depth 16
                if ($parsed -isnot [System.Collections.IDictionary]) { throw 'Request must be an object.' }
                $request=ConvertTo-LabRequest $parsed $id
                $action=$request.action
            } catch {
                $reply=@{ ok=$false; error=@{code='invalid_request'} }
            }
            Write-LabJson $claim @{ schema=1; id=$id; action=$action; runId=$runId; acceptedUtc=$acceptedUtc }
            # Never retain raw keyboard text or guest source as a controller log.
            [IO.File]::Delete($path)
            if ($request) { $reply=Invoke-LabWorker $request }
            $response=@{ schema=1; id=$id; action=$action; runId=$runId; acceptedUtc=$acceptedUtc; completedUtc=[DateTime]::UtcNow.ToString('o'); ok=$reply.ok }
            foreach ($key in @('result','error','outcome')) { if ($reply.ContainsKey($key)) { $response[$key]=$reply[$key] } }
            Write-LabJson (Join-Path $outbox ($id + '.json')) $response
            if ($reply.ContainsKey('fatal') -and $reply.fatal) {
                $state='deadline_exceeded_outcome_unknown'
                Write-LabJson (Join-Path $ExchangeDirectory ('controller-ended-' + $runId + '.json')) @{ state=$state; runId=$runId; vmId=$VmId.ToString(); utc=[DateTime]::UtcNow.ToString('o') }
                # Exit only this dedicated controller process, never a VM/VMMS.
                [Environment]::Exit(124)
            }
            if ($request -and $request.action -ceq 'quit') { $state='quit'; break }
        }
        if ($state -eq 'quit') { break }
    }
    if ($state -eq 'running') { $state=if ($requestCount -ge 10000) { 'request_limit' } else { 'eight_hour_deadline' } }
} finally {
    $commands.CompleteAdding()
    # A stuck PowerShell Direct disconnect must not extend the 8-hour lifetime.
    if ($worker) {
        [void] (Wait-Job -Job $worker -Timeout 3)
        if ($worker.State -notin @('Completed','Failed','Stopped')) { [Environment]::Exit(124) }
        Remove-Job -Job $worker -Force -ErrorAction SilentlyContinue
    }
    if ($pinned.Contains($ExchangeDirectory)) {
        $ended=Join-Path $ExchangeDirectory ('controller-ended-' + $runId + '.json')
        if (-not [IO.File]::Exists($ended)) {
            Write-LabJson $ended @{ schema=1; state=$state; runId=$runId; vmId=$VmId.ToString(); requests=$requestCount; utc=[DateTime]::UtcNow.ToString('o') }
        }
    }
    for ($i=$pins.Count-1; $i -ge 0; $i--) { $pins[$i].Dispose() }
    $commands.Dispose(); $replies.Dispose()
}
