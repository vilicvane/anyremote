#requires -Version 7.2
# Reload decisions and output wake regressions. Creates only temporary logs and
# an owned hidden test child; no elevation, services, registry, tasks or VM changes.
$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot 'WindowsSessionRunner.ps1')
$cases = @(
    @{ name = 'observed stopped in a shared host'; state = 'Stopped'; current = 0; exited = $false; expected = 'stopped' }
    @{ name = 'trigger restarted after retained process exit'; state = 'Running'; current = 43; exited = $true; expected = 'restarted' }
    @{ name = 'PID change without exit proof'; state = 'Running'; current = 43; exited = $false; expected = $null }
    @{ name = 'original process still running'; state = 'Running'; current = 42; exited = $false; expected = $null }
    @{ name = 'same numeric PID is not a new instance'; state = 'Running'; current = 42; exited = $true; expected = $null }
    @{ name = 'SCM has no running process'; state = 'Running'; current = 0; exited = $true; expected = $null }
    @{ name = 'stop still pending'; state = 'Stop Pending'; current = 42; exited = $false; expected = $null }
    @{ name = 'new instance not yet ready'; state = 'Start Pending'; current = 43; exited = $true; expected = $null }
)
foreach ($case in $cases) {
    $actual = Get-SessionRunnerStopOutcome $case.state $case.current 42 $case.exited
    if ($actual -cne $case.expected) { throw "Unexpected reload decision: $($case.name) ($actual)" }
    Write-Output "PASS $($case.name)"
}

# Installation Go must never outlive the prepared coordinator or begin a reload
# without the complete existing service budget plus installation margin.
$aliveTask = @{ exit = Join-Path ([IO.Path]::GetTempPath()) ('missing-session-exit-' + [Guid]::NewGuid().ToString('N')) }
Assert-SessionRunnerBudget $aliveTask ([DateTime]::UtcNow.AddSeconds(300)) 210
foreach ($case in @(
    @{ name = 'expired installation'; task = $aliveTask; deadline = [DateTime]::UtcNow.AddSeconds(-1); margin = 0 },
    @{ name = 'insufficient service budget'; task = $aliveTask; deadline = [DateTime]::UtcNow.AddSeconds(200); margin = 210 },
    @{ name = 'coordinator already exited'; task = @{ exit = $PSCommandPath }; deadline = [DateTime]::UtcNow.AddSeconds(300); margin = 0 }
)) {
    $rejected = $false
    try { Assert-SessionRunnerBudget $case.task $case.deadline $case.margin } catch { $rejected = $true }
    if (!$rejected) { throw "Installation admitted: $($case.name)" }
    Write-Output "PASS $($case.name)"
}

# Compile production code together with a low-privilege test fixture. Production
# Global events are SYSTEM/Administrators-only; an anonymous event exercises the
# exact output pump and scan/wait contract without requesting elevation.
$fixtureSource = @'
public sealed class SessionRunnerTestFixture : IDisposable {
    readonly System.Diagnostics.Process child;
    readonly FileStream output;
    readonly FileStream errors;
    readonly AutoResetEvent changed = new AutoResetEvent(false);
    readonly Task outputTask;
    readonly Task errorTask;
    readonly Task completion;
    public string OnWaitCommand { get; set; }
    public int WaitCount { get; private set; }
    public bool Alive { get { return !child.HasExited; } }
    public bool OutputOpen { get { return output.CanWrite; } }
    public SessionRunnerTestFixture(string directory, string shell, string script, bool failOutput) {
        output = new FileStream(Path.Combine(directory, "stdout.jsonl"), FileMode.CreateNew,
            FileAccess.Write, FileShare.ReadWrite, 1, FileOptions.WriteThrough);
        errors = new FileStream(Path.Combine(directory, "stderr.log"), FileMode.CreateNew,
            FileAccess.Write, FileShare.ReadWrite, 1, FileOptions.WriteThrough);
        var info = new System.Diagnostics.ProcessStartInfo(shell) {
            UseShellExecute=false, CreateNoWindow=true, RedirectStandardInput=true,
            RedirectStandardOutput=true, RedirectStandardError=true
        };
        foreach (var arg in new[] {"-NoLogo", "-NoProfile", "-NonInteractive", "-File", script}) info.ArgumentList.Add(arg);
        child = System.Diagnostics.Process.Start(info);
        outputTask = AnyRemoteSessionOutput.CopyAsync(child.StandardOutput.BaseStream,
            failOutput ? new FailedDestination() : output, Notify);
        errorTask = AnyRemoteSessionOutput.CopyAsync(child.StandardError.BaseStream, errors, Notify);
        completion = Complete(Path.Combine(directory, "exit.json"));
    }
    async Task Complete(string path) {
        string json;
        try {
            await AnyRemoteSessionOutput.DrainAsync(child.WaitForExitAsync(), outputTask, errorTask).ConfigureAwait(false);
            json = "{\"exit_code\":" + child.ExitCode + ",\"error\":null}";
        } catch (IOException) { json = "{\"exit_code\":null,\"error\":\"injected destination failure\"}"; }
        AnyRemoteSessionOutput.PublishExit(path, json, Notify);
    }
    public void Notify() { changed.Set(); }
    public void Send(string command) { child.StandardInput.WriteLine(command); child.StandardInput.Flush(); }
    public void Wait(int milliseconds) {
        WaitCount++;
        // Deliberately produce between the consumer's scan and WaitOne. The
        // auto-reset event must retain this wake even if the producer wins.
        string command = OnWaitCommand;
        OnWaitCommand = null;
        if (command != null) Send(command);
        changed.WaitOne(milliseconds);
    }
    public void Dispose() {
        try {
            if (!child.HasExited) {
                Send("quit");
                if (!child.WaitForExit(3000)) { child.Kill(); if (!child.WaitForExit(3000)) throw new TimeoutException("Owned test child did not exit."); }
            }
            if (!completion.Wait(3000)) throw new TimeoutException("Test output completion did not finish.");
            // Drain both pumps before disposing the callback target, including
            // the surviving stderr pump after the injected stdout failure.
            try { Task.WhenAll(outputTask, errorTask).Wait(3000); } catch (AggregateException) { }
        } finally { output.Dispose(); errors.Dispose(); child.Dispose(); changed.Dispose(); }
    }
    sealed class FailedDestination : MemoryStream {
        public override Task WriteAsync(byte[] buffer, int offset, int count, CancellationToken cancellation) {
            return Task.FromException(new IOException("injected destination failure"));
        }
    }
}
public static class SessionRunnerConsumerTest {
    public static void Run() {
        string name = "Local\\AnyRemote-Runner-Consumer-Test-" + Guid.NewGuid().ToString("N");
        using (var first = new Mutex(false, name)) {
            AnyRemoteSessionSignal.ClaimConsumer(first.SafeWaitHandle);
            try {
                Task.Run(() => {
                    using (var second = Mutex.OpenExisting(name)) {
                        try { AnyRemoteSessionSignal.ClaimConsumer(second.SafeWaitHandle); }
                        catch (InvalidOperationException) { return; }
                        AnyRemoteSessionSignal.Release(second.SafeWaitHandle);
                        throw new Exception("A second consumer acquired the existing reader's mutex.");
                    }
                }).GetAwaiter().GetResult();
            } finally { AnyRemoteSessionSignal.Release(first.SafeWaitHandle); }
            // A later wrapper may consume after the original wrapper returns.
            Task.Run(() => {
                using (var second = Mutex.OpenExisting(name)) {
                    AnyRemoteSessionSignal.ClaimConsumer(second.SafeWaitHandle);
                    AnyRemoteSessionSignal.Release(second.SafeWaitHandle);
                }
            }).GetAwaiter().GetResult();
        }
    }
}
'@
Add-Type -TypeDefinition ((Get-SessionRunnerNativeSource) + "`n" + $fixtureSource)

function Assert-RunnerDescriptor([string]$Name, [string]$Sddl, [bool]$Accepted) {
    $descriptor = [Security.AccessControl.RawSecurityDescriptor]::new($Sddl)
    $bytes = [byte[]]::new($descriptor.BinaryLength)
    $descriptor.GetBinaryForm($bytes, 0)
    $failure = $null
    try { [AnyRemoteSessionSignal]::ValidateDescriptor($bytes) } catch { $failure = $_ }
    if (($null -eq $failure) -ne $Accepted) { throw "Unexpected notification ACL decision: $Name" }
    Write-Output "PASS $Name"
}
Assert-RunnerDescriptor 'trusted protected notification' 'O:BAG:BAD:P(A;;GA;;;SY)(A;;GA;;;BA)' $true
Assert-RunnerDescriptor 'untrusted event owner rejected' 'O:BUG:BAD:P(A;;GA;;;SY)(A;;GA;;;BA)' $false
Assert-RunnerDescriptor 'untrusted event access rejected' 'O:BAG:BAD:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;0x2;;;BU)' $false
Assert-RunnerDescriptor 'inherited event ACL rejected' 'O:BAG:BAD:(A;;GA;;;SY)(A;;GA;;;BA)' $false
Assert-RunnerDescriptor 'null event ACL rejected' 'O:BAG:BAD:NO_ACCESS_CONTROL' $false
[SessionRunnerConsumerTest]::Run()
Write-Output 'PASS competing consumer refused; subsequent consumer admitted'

$temporary = Join-Path ([IO.Path]::GetTempPath()) ('AnyRemote-Runner-Test-' + [Guid]::NewGuid().ToString('N'))
$null = New-Item -ItemType Directory -Path $temporary
$childScript = Join-Path $temporary 'child.ps1'
[IO.File]::WriteAllText($childScript, @'
$ErrorActionPreference = 'Stop'
[Console]::OutputEncoding = [Text.UTF8Encoding]::new($false)
while ($true) {
    $command = [Console]::ReadLine()
    switch ($command) {
        'prepare' { [Console]::Out.WriteLine('{"event":"prepared","data":{"probe":true}}') }
        'partial' { [Console]::Out.Write('{"event":"fragment","data":{"text":"') }
        'finish' { [Console]::Out.WriteLine('测试"}}') }
        'stderr' { [Console]::Error.Write('stderr while alive'); [Console]::Error.Flush() }
        'quit' { exit 0 }
        default { throw "Unexpected test command: $command" }
    }
    [Console]::Out.Flush()
}
'@, [Text.UTF8Encoding]::new($false))

function New-TestTask([string]$Directory) {
    $null = New-Item -ItemType Directory -Path $Directory
    return @{ directory = $Directory; stdout = Join-Path $Directory 'stdout.jsonl';
        stderr = Join-Path $Directory 'stderr.log'; exit = Join-Path $Directory 'exit.json' }
}
function Wait-TestExit($Fixture, $Task) {
    $deadline = [DateTime]::UtcNow.AddSeconds(10)
    while (!(Test-Path -LiteralPath $Task.exit)) {
        $remaining = ($deadline - [DateTime]::UtcNow).TotalMilliseconds
        if ($remaining -le 0) { throw 'No exit notification before deadline.' }
        $Fixture.Wait([int][Math]::Ceiling($remaining))
    }
    return Get-Content -LiteralPath $Task.exit -Raw | ConvertFrom-Json
}
function Read-TestOpenFile([string]$Path) {
    $file = [IO.File]::Open($Path, 'Open', 'Read', 'ReadWrite')
    try {
        $reader = [IO.StreamReader]::new($file, [Text.Encoding]::UTF8)
        try { return $reader.ReadToEnd() } finally { $reader.Dispose() }
    } finally { $file.Dispose() }
}
try {
    $task = New-TestTask (Join-Path $temporary 'normal')
    $fixture = [SessionRunnerTestFixture]::new($task.directory, (Join-Path $PSHOME 'pwsh.exe'), $childScript, $false)
    try {
        $fixture.OnWaitCommand = 'prepare'
        $clock = [Diagnostics.Stopwatch]::StartNew()
        $prepared = Wait-SessionRunnerEvent $fixture $task 'prepared' ([DateTime]::UtcNow.AddSeconds(10))
        if (!$prepared.data.probe -or !$fixture.Alive -or !$fixture.OutputOpen -or $fixture.WaitCount -lt 1) {
            throw 'Prepared was not consumed through a wake with child/log still open.'
        }
        Write-Output "PASS prepared consumed with child and output open ($([Math]::Round($clock.Elapsed.TotalMilliseconds)) ms)"

        $fixture.OnWaitCommand = 'partial'
        $fixture.Wait(10000)
        if (@(Read-SessionRunnerEvents $task.stdout | Where-Object event -eq 'fragment').Count) { throw 'Partial line was consumed.' }
        $fixture.OnWaitCommand = 'finish'
        $fragment = Wait-SessionRunnerEvent $fixture $task 'fragment' ([DateTime]::UtcNow.AddSeconds(10))
        if ($fragment.data.text -cne '测试') { throw 'Completed UTF-8 line was not preserved.' }
        Write-Output 'PASS partial line waits for later completed UTF-8 line'

        $fixture.OnWaitCommand = 'stderr'
        $fixture.Wait(10000)
        if ((Read-TestOpenFile $task.stderr) -cne 'stderr while alive' -or !$fixture.Alive) { throw 'Stderr was not signaled while alive.' }
        Write-Output 'PASS stderr write wakes consumer while child remains alive'

        # A log already containing the desired event must be consumed without
        # waiting, even if all prior notifications have coalesced/been consumed.
        $waits = $fixture.WaitCount
        $null = Wait-SessionRunnerEvent $fixture $task 'prepared' ([DateTime]::UtcNow.AddSeconds(10))
        if ($fixture.WaitCount -ne $waits) { throw 'Existing prepared event waited for a fresh signal.' }
        Write-Output 'PASS scan precedes wait and does not require another notification'

        $fixture.OnWaitCommand = 'quit'
        $exit = Wait-TestExit $fixture $task
        if ($null -ne $exit.error -or $exit.exit_code -ne 0) { throw 'Normal exit was not published.' }
        $failure = $null
        try { $null = Wait-SessionRunnerEvent $fixture $task 'absent' ([DateTime]::UtcNow.AddSeconds(10)) } catch { $failure = $_ }
        if (!$failure -or !$failure.Exception.Message.Contains('Coordinator exited')) { throw 'Exit did not terminate an unmet event wait.' }
        Write-Output 'PASS atomic exit publication wakes and terminates unmet event wait'
    } finally { $fixture.Dispose() }

    $task = New-TestTask (Join-Path $temporary 'failed-pump')
    $fixture = [SessionRunnerTestFixture]::new($task.directory, (Join-Path $PSHOME 'pwsh.exe'), $childScript, $true)
    try {
        $fixture.OnWaitCommand = 'prepare'
        $exit = Wait-TestExit $fixture $task
        if (!$fixture.Alive -or $null -ne $exit.exit_code -or $exit.error -cne 'injected destination failure') {
            throw 'Pump failure waited for child exit or falsely reported child exit.'
        }
        Write-Output 'PASS failed pump publishes error and wakes before child exit'
    } finally { $fixture.Dispose() }
} finally {
    # Only this test's exact, freshly created temporary directory is removed.
    $resolved = [IO.Path]::GetFullPath($temporary)
    $parent = [IO.Path]::TrimEndingDirectorySeparator([IO.Path]::GetFullPath([IO.Path]::GetTempPath()))
    if ([IO.Path]::GetDirectoryName($resolved) -cne $parent -or
        !([IO.Path]::GetFileName($resolved)).StartsWith('AnyRemote-Runner-Test-')) { throw 'Unsafe test cleanup path.' }
    Remove-Item -LiteralPath $resolved -Recurse -Force
}
