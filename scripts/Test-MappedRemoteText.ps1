#requires -Version 5.1
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$BinaryDirectory,
    [Parameter(Mandatory)][string]$ViewerTestExe,
    [Parameter(Mandatory)][string]$TipDll,
    [Parameter(Mandatory)][string]$EvidenceDirectory
)

# Run as the interactive, ordinary lab user after enabling this build's TIP.
# The source owns foreground on the VM console. The actual mapped viewer runs
# on a separate desktop of the same session so it can use DXGI without taking it.
$ErrorActionPreference = 'Stop'
if ([Environment]::MachineName -notin 'ANYREMOTE-LAB', 'ANYREMOTE-A9457' -or
    [Diagnostics.Process]::GetCurrentProcess().SessionId -eq 0) { throw 'Interactive AnyRemote lab VM required.' }
$BinaryDirectory = (Resolve-Path -LiteralPath $BinaryDirectory).Path
$ViewerTestExe = (Resolve-Path -LiteralPath $ViewerTestExe).Path
$TipDll = (Resolve-Path -LiteralPath $TipDll).Path
$EvidenceDirectory = [IO.Path]::GetFullPath($EvidenceDirectory)
if (Test-Path -LiteralPath $EvidenceDirectory) { throw 'Use a new evidence directory.' }
$work = (New-Item -ItemType Directory -Path (Join-Path $EvidenceDirectory 'work')).FullName

Add-Type -TypeDefinition @'
using System;
using System.ComponentModel;
using System.Diagnostics;
using System.IO;
using System.Runtime.InteropServices;
using System.Text;

public sealed class MappedTextChild : IDisposable {
    readonly StreamWriter log;
    public readonly Process Process;
    [DllImport("user32")] public static extern bool AllowSetForegroundWindow(uint pid);
    public MappedTextChild(string exe, string args, string path) {
        log = new StreamWriter(new FileStream(path, FileMode.CreateNew, FileAccess.Write, FileShare.ReadWrite), new UTF8Encoding(false));
        log.AutoFlush = true;
        var config = new ProcessStartInfo(exe,args) {
            UseShellExecute=false, CreateNoWindow=true, RedirectStandardInput=true,
            RedirectStandardOutput=true, RedirectStandardError=true,
            StandardOutputEncoding=Encoding.UTF8, StandardErrorEncoding=Encoding.UTF8
        };
        Process = new Process { StartInfo=config };
        DataReceivedEventHandler receive = (s,e) => { if(e.Data!=null) lock(log) log.WriteLine(e.Data); };
        Process.OutputDataReceived += receive;
        Process.ErrorDataReceived += receive;
        try { Process.Start(); Process.BeginOutputReadLine(); Process.BeginErrorReadLine(); }
        catch { log.Dispose(); throw; }
    }
    public void Send(string command) { Process.StandardInput.WriteLine(command); Process.StandardInput.Flush(); }
    public void Dispose() {
        if(!Process.HasExited) {
            Process.StandardInput.Close();
            if(!Process.WaitForExit(8000)) Process.Kill();
        }
        Process.WaitForExit(); Process.Dispose(); log.Dispose();
    }
}

public sealed class MappedTextViewer : IDisposable {
    [StructLayout(LayoutKind.Sequential,CharSet=CharSet.Unicode)] struct Startup {
        public int cb; public string reserved,desktop,title;
        public int x,y,cx,cy,charsX,charsY,fill,flags; public short show,reserved2;
        public IntPtr ptr,input,output,error;
    }
    [StructLayout(LayoutKind.Sequential)] struct Handles { public IntPtr process,thread; public uint pid,tid; }
    [DllImport("user32",CharSet=CharSet.Unicode,SetLastError=true)]
    static extern IntPtr CreateDesktopW(string desktop,IntPtr device,IntPtr mode,uint flags,uint access,IntPtr security);
    [DllImport("user32")] static extern bool CloseDesktop(IntPtr desktop);
    [DllImport("kernel32",CharSet=CharSet.Unicode,SetLastError=true)]
    static extern bool CreateProcessW(string exe,StringBuilder cmd,IntPtr p,IntPtr t,bool inherit,uint flags,IntPtr env,string cwd,ref Startup start,out Handles handles);
    [DllImport("kernel32")] static extern bool CloseHandle(IntPtr handle);
    [DllImport("kernel32",SetLastError=true)] static extern uint WaitForSingleObject(IntPtr handle,uint ms);
    [DllImport("kernel32",SetLastError=true)] static extern bool GetExitCodeProcess(IntPtr handle,out uint code);
    [DllImport("kernel32",SetLastError=true)] static extern bool TerminateProcess(IntPtr handle,uint code);
    readonly IntPtr desktop, process;
    public MappedTextViewer(string exe, string cwd) {
        var name = "AnyRemoteValidation-" + Guid.NewGuid().ToString("N");
        desktop = CreateDesktopW(name,IntPtr.Zero,IntPtr.Zero,0,0x000F01FF,IntPtr.Zero);
        if(desktop==IntPtr.Zero) throw new Win32Exception();
        try {
            var start = new Startup { cb=Marshal.SizeOf(typeof(Startup)), desktop="winsta0\\"+name };
            var cmd = new StringBuilder("\""+exe+"\" --ignored --exact native_ime::tests::mapped_lab::mapped_viewer_edits_real_tsf_fixture");
            Handles h;
            if(!CreateProcessW(exe,cmd,IntPtr.Zero,IntPtr.Zero,false,0x08000000,IntPtr.Zero,cwd,ref start,out h))
                throw new Win32Exception();
            process=h.process;
            CloseHandle(h.thread);
        } catch { CloseDesktop(desktop); throw; }
    }
    public bool Wait(uint milliseconds) {
        uint outcome=WaitForSingleObject(process,milliseconds);
        if(outcome==0) return true;
        if(outcome==258) return false;
        throw new Win32Exception();
    }
    public uint ExitCode { get {
        uint code;
        if(!GetExitCodeProcess(process,out code)) throw new Win32Exception();
        return code;
    }}
    public void Dispose() {
        try {
            if(!Wait(0) && TerminateProcess(process,1)) Wait(8000);
        } finally { CloseHandle(process); CloseDesktop(desktop); }
    }
}
'@

function Wait-FixtureEvent($child, [string]$file, [string]$event) {
    $until = [DateTime]::UtcNow.AddSeconds(30)
    do {
        $stream = [IO.File]::Open($file, 'Open', 'Read', 'ReadWrite')
        $reader = New-Object IO.StreamReader $stream
        try { $lines = $reader.ReadToEnd().Split([char]10) } finally { $reader.Dispose() }
        foreach ($line in $lines) {
            if ($line.StartsWith('{')) {
                try { $value = $line | ConvertFrom-Json } catch { continue }
                if ($value.event -eq $event) { return $value }
            }
        }
        if ($child.Process.HasExited) { throw "Process exited before $event. See $file." }
        Start-Sleep -Milliseconds 75
    } while ([DateTime]::UtcNow -lt $until)
    throw "Timeout waiting for $event in $file."
}

$previous = $env:ANYREMOTE_MAPPED_IME_LAB
try {
    & (Join-Path $BinaryDirectory 'anyremote-debug-client.exe') identities --directory (Join-Path $EvidenceDirectory 'identity')
    if ($LASTEXITCODE -ne 0) { throw 'Could not create test identities.' }
    $hostExe = Join-Path $BinaryDirectory 'anyremote-windows-host.exe'
    $fixture = [MappedTextChild]::new($hostExe, '--text-fixture', "$work\fixture.log")
    $ready = Wait-FixtureEvent $fixture "$work\fixture.log" 'text_fixture_ready'
    $null = [MappedTextChild]::AllowSetForegroundWindow($fixture.Process.Id)
    $fixture.Send('{"id":1,"command":"focus","target":"rich"}')
    $argsLine = '--listen 127.0.0.1:0 --identity "{0}\identity\server.json" --window {1} --text-service "{2}" --software' -f $EvidenceDirectory, [uint64]$ready.hwnd, $TipDll
    $session = [MappedTextChild]::new($hostExe, $argsLine, "$work\host.log")
    $ready = Wait-FixtureEvent $session "$work\host.log" 'ready'
    [IO.File]::WriteAllText("$work\listen", $ready.listen)
    $env:ANYREMOTE_MAPPED_IME_LAB = $EvidenceDirectory
    $viewer = [MappedTextViewer]::new($ViewerTestExe, $work)
    $next = 0
    $until = [DateTime]::UtcNow.AddMinutes(2)
    while (-not $viewer.Wait(50)) {
        if ([DateTime]::UtcNow -ge $until) { throw 'Mapped viewer test timed out.' }
        $command = Join-Path $work "cmd-$next.json"
        if (Test-Path -LiteralPath $command) {
            $line = [IO.File]::ReadAllText($command)
            if (($line | ConvertFrom-Json).command -eq 'focus') {
                $null = [MappedTextChild]::AllowSetForegroundWindow($fixture.Process.Id)
            }
            $fixture.Send($line)
            $next++
        }
    }
    if ($viewer.ExitCode -ne 0 -or -not (Test-Path -LiteralPath "$work\verified")) {
        throw "Mapped viewer exited with $($viewer.ExitCode). See native observations in $work."
    }
    Get-Content -LiteralPath "$work\verified"
} finally {
    $env:ANYREMOTE_MAPPED_IME_LAB = $previous
    if ($viewer) { $viewer.Dispose() }
    if ($session) { $session.Dispose() }
    if ($fixture) { $fixture.Dispose() }
}
