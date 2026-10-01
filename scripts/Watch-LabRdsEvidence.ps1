#Requires -Version 7.0
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string] $OutDirectory,
    [ValidateRange(1,180)][int] $Seconds = 180
)

# Guest-only observer. Reads service/module/event state and writes only this new
# artifacts directory. It never starts tasks, controls services or writes registry.
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$labRoot = 'C:\AnyRemoteLab'
$dllName = 'anyremote_rds_provider.dll'

function Assert-NoReparse([string] $Path) {
    $item = [IO.FileInfo]::new($Path)
    if (-not $item.Exists) { $item = [IO.DirectoryInfo]::new($Path) }
    while ($null -ne $item) {
        if ($item.Exists -and ($item.Attributes -band [IO.FileAttributes]::ReparsePoint)) { throw "Reparse point refused: $($item.FullName)" }
        if ($item -is [IO.FileInfo]) { $item = $item.Directory } else { $item = $item.Parent }
    }
}

function Get-ReadError($Record) {
    $exception = $Record.Exception
    $codes = @()
    $denied = $Record.CategoryInfo.Category -in @('PermissionDenied', 'SecurityError')
    for ($depth = 0; $null -ne $exception -and $depth -lt 12; $depth++) {
        $native = if ($null -ne $exception.PSObject.Properties['NativeErrorCode']) { $exception.NativeErrorCode } else { $null }
        if ($exception -is [UnauthorizedAccessException] -or $native -eq 5 -or $exception.HResult -eq -2147024891) { $denied = $true }
        if ($null -ne $exception.PSObject.Properties['StatusCode'] -and [string]$exception.StatusCode -eq 'AccessDenied') { $denied = $true }
        $codes += @{ type = $exception.GetType().FullName; native_error_code = $native; hresult = ('0x{0:X8}' -f $exception.HResult) }
        $exception = $exception.InnerException
    }
    return @{ category = $(if ($denied) { 'access_denied' } else { 'read_error' }); error_id = $Record.FullyQualifiedErrorId;
        message = $Record.Exception.Message; exception_codes = $codes }
}

function Write-NewJson([string] $Path, $Value) {
    $bytes = [Text.UTF8Encoding]::new($false).GetBytes(($Value | ConvertTo-Json -Depth 18))
    $stream = [IO.FileStream]::new($Path, [IO.FileMode]::CreateNew, [IO.FileAccess]::Write, [IO.FileShare]::Read)
    try { $stream.Write($bytes, 0, $bytes.Length); $stream.Flush($true) } finally { $stream.Dispose() }
}

function Get-ServiceSample([int] $Index, [double] $ElapsedSeconds) {
    $sample = [ordered]@{ index = $Index; utc = [DateTime]::UtcNow.ToString('o'); elapsed_seconds = $ElapsedSeconds;
        service_query = 'not_attempted'; service_state = $null; service_process_id = $null; service_error = $null;
        module_query = 'not_attempted'; module_error = $null; matching_modules = @(); process_start_utc = $null;
        service_pid_stable_during_sample = $null; service_after = $null; service_after_error = $null }
    $process = $null
    try {
        $service = Get-CimInstance -ClassName Win32_Service -Filter "Name='TermService'" -Property Name, State, ProcessId -OperationTimeoutSec 3
        if ($null -eq $service) { $sample.service_query = 'not_found'; return $sample }
        $sample.service_query = 'observed'
        $sample.service_state = [string]$service.State
        $sample.service_process_id = [uint32]$service.ProcessId
        if ($service.State -ne 'Running' -or $service.ProcessId -eq 0) { $sample.module_query = 'service_not_running'; return $sample }
        try {
            $process = [Diagnostics.Process]::GetProcessById([int]$service.ProcessId)
            $sample.process_start_utc = $process.StartTime.ToUniversalTime().ToString('o')
            foreach ($module in $process.Modules) {
                # Enumerate locally, but retain only the exact probe basename.
                # FileName is the OS-reported full loaded path, never an inferred path.
                if ($module.ModuleName -ieq $dllName) {
                    $sample.matching_modules += @{ module_name = $module.ModuleName; full_path = $module.FileName;
                        base_address_hex = ('0x{0:X}' -f $module.BaseAddress.ToInt64()); bytes = $module.ModuleMemorySize }
                }
            }
            $sample.module_query = 'observed'
        } catch {
            $sample.module_error = Get-ReadError $_
            $sample.module_query = $sample.module_error.category
        }
        try {
            $after = Get-CimInstance -ClassName Win32_Service -Filter "Name='TermService'" -Property Name, State, ProcessId -OperationTimeoutSec 3
            if ($null -ne $after) {
                $sample.service_after = @{ state = [string]$after.State; process_id = [uint32]$after.ProcessId }
                $sample.service_pid_stable_during_sample = $after.State -eq 'Running' -and $after.ProcessId -eq $service.ProcessId
            } else { $sample.service_pid_stable_during_sample = $false }
        } catch { $sample.service_after_error = Get-ReadError $_ }
    } catch {
        $sample.service_error = Get-ReadError $_
        $sample.service_query = $sample.service_error.category
    } finally {
        if ($null -ne $process) { $process.Dispose() }
    }
    $sample.finished_utc = [DateTime]::UtcNow.ToString('o')
    return $sample
}

function Convert-RelatedEvent($Event, [string] $LogName, [uint32[]] $ServiceProcessIds, [switch] $RemoteConnectionManager) {
    $xml = [xml]$Event.ToXml()
    $reasons = [Collections.Generic.List[string]]::new()
    $references = [Collections.Generic.HashSet[string]]::new([StringComparer]::OrdinalIgnoreCase)
    $safeData = [ordered]@{}
    $eventProcessId = [uint32]0
    $execution = $xml.SelectSingleNode('/*[local-name()="Event"]/*[local-name()="System"]/*[local-name()="Execution"]')
    if ($null -ne $execution) { $null = [uint32]::TryParse($execution.GetAttribute('ProcessID'), [ref]$eventProcessId) }
    if ($eventProcessId -ne 0 -and $ServiceProcessIds -contains $eventProcessId) { $reasons.Add('event_execution_pid_matches_observed_service_host') }
    if ($RemoteConnectionManager) { $reasons.Add('RemoteConnectionManager_channel') }
    foreach ($node in $xml.SelectNodes('/*[local-name()="Event"]/*[local-name()="EventData"]/*[local-name()="Data"]')) {
        $name = $node.GetAttribute('Name')
        $value = $node.InnerText
        foreach ($token in @('anyremote_rds_provider.dll', 'AnyRemoteRdsProviderProbe-', 'AnyRemoteProbe', '81FF33AE-3817-461E-A535-2925BF119456', 'TermService', 'Remote Desktop Services', 'UmRdpService')) {
            if ($value.IndexOf($token, [StringComparison]::OrdinalIgnoreCase) -ge 0) { $null = $references.Add($token) }
        }
        if ($name -match '^(ProcessId|ProcessID|FaultingProcessId|ClientProcessId)$') {
            $parsed = [uint32]0
            $valid = if ($value -match '^0x[0-9a-fA-F]+$') {
                [uint32]::TryParse($value.Substring(2), [Globalization.NumberStyles]::HexNumber, [Globalization.CultureInfo]::InvariantCulture, [ref]$parsed)
            } else { [uint32]::TryParse($value, [ref]$parsed) }
            if ($valid -and $parsed -ne 0 -and $ServiceProcessIds -contains $parsed) { $reasons.Add('event_data_pid_matches_observed_service_host'); $safeData[$name] = $parsed }
        }
        # Do not emit Message, raw XML, arbitrary EventData, WER attachments,
        # command lines or unrelated process details. Keep only diagnostic codes.
        if ($name -match '^(ErrorCode|Error|Status|StatusCode|HResult|Result|Win32Error|NTStatus)$' -and
            $value -match '^(0x[0-9a-fA-F]+|-?[0-9]+|[A-Z][A-Z0-9_]{1,100})$') { $safeData[$name] = $value }
    }
    # Some providers use UserData instead of EventData. Match fixed identifiers
    # in memory, but retain only which identifier matched, never the source text.
    foreach ($node in $xml.SelectNodes('/*[local-name()="Event"]/*[local-name()="UserData"]//*[not(*)]')) {
        foreach ($token in @('anyremote_rds_provider.dll', 'AnyRemoteRdsProviderProbe-', 'AnyRemoteProbe', '81FF33AE-3817-461E-A535-2925BF119456', 'TermService', 'Remote Desktop Services', 'UmRdpService')) {
            if ($node.InnerText.IndexOf($token, [StringComparison]::OrdinalIgnoreCase) -ge 0) { $null = $references.Add($token) }
        }
    }
    if ($references.Count -gt 0) { $reasons.Add('fixed_probe_or_service_reference') }
    if ($reasons.Count -eq 0) { return $null }
    return [ordered]@{ log_name = $LogName; provider = $Event.ProviderName; event_id = $Event.Id; record_id = $Event.RecordId;
        time_utc = $Event.TimeCreated.ToUniversalTime().ToString('o'); level = $Event.Level; event_process_id = $eventProcessId;
        correlation = @($reasons.ToArray()); reference_tokens = @($references | Sort-Object); diagnostic_fields = $safeData }
}

$computer = Get-CimInstance Win32_ComputerSystem
$os = Get-CimInstance Win32_OperatingSystem
if ($env:COMPUTERNAME -ne 'ANYREMOTE-LAB' -or $computer.Manufacturer -ne 'Microsoft Corporation' -or
    $computer.Model -ne 'Virtual Machine' -or $os.OperatingSystemSKU -ne 48 -or $os.ProductType -ne 1 -or
    [int]$os.BuildNumber -lt 22000 -or -not [Environment]::Is64BitProcess) { throw 'This observer accepts only the ANYREMOTE-LAB Windows 11 Pro Hyper-V guest.' }
$out = [IO.Path]::GetFullPath($OutDirectory).TrimEnd('\')
$artifacts = Join-Path $labRoot 'artifacts'
if (-not $out.StartsWith($artifacts + '\', [StringComparison]::OrdinalIgnoreCase)) { throw 'Use a new output directory below the guest lab artifacts directory.' }
Assert-NoReparse $out
if (Test-Path -LiteralPath $out) { throw 'Observer output directory must never be reused.' }
if (-not [IO.Directory]::Exists((Split-Path -Parent $out))) { throw 'Output parent directory must already exist.' }
$null = [IO.Directory]::CreateDirectory($out)
Assert-NoReparse $out
$started = [DateTime]::UtcNow
$watch = [Diagnostics.Stopwatch]::StartNew()
$processIds = [Collections.Generic.HashSet[uint32]]::new()
$counts = @{ samples = 0; module_observations = 0; module_present = 0; module_access_denied = 0; service_read_errors = 0; restart_boundary_samples = 0 }
$samplingError = $null
$writer = [IO.StreamWriter]::new([IO.FileStream]::new((Join-Path $out 'samples.jsonl'), [IO.FileMode]::CreateNew, [IO.FileAccess]::Write, [IO.FileShare]::Read), [Text.UTF8Encoding]::new($false))
$writer.AutoFlush = $true
try {
    for ($index = 0; $index -lt $Seconds -and $watch.Elapsed.TotalSeconds -lt $Seconds; $index++) {
        $sample = Get-ServiceSample $index $watch.Elapsed.TotalSeconds
        $writer.WriteLine(($sample | ConvertTo-Json -Depth 12 -Compress))
        $counts.samples++
        if ($sample.service_process_id -gt 0) { $null = $processIds.Add([uint32]$sample.service_process_id) }
        if ($sample.module_query -eq 'observed') { $counts.module_observations++ }
        if ($sample.matching_modules.Count -gt 0) { $counts.module_present++ }
        if ($sample.module_query -eq 'access_denied') { $counts.module_access_denied++ }
        if ($sample.service_query -notin @('observed', 'not_found')) { $counts.service_read_errors++ }
        if ($sample.service_pid_stable_during_sample -eq $false) { $counts.restart_boundary_samples++ }
        if ($index -eq 0) {
            Write-NewJson (Join-Path $out 'ready.json') @{ ready = $true; observer_pid = $PID; started_utc = $started.ToString('o'); output_directory = $out; seconds = $Seconds; first_sample_written = $true }
        }
        # Skip missed slots instead of issuing a burst after a slow query.
        $elapsed = $watch.Elapsed.TotalSeconds
        $nextSlot = [Math]::Min($Seconds, [Math]::Floor($elapsed) + 1)
        $waitMilliseconds = [Math]::Min(1000, [Math]::Max(0, [Math]::Ceiling(($nextSlot - $elapsed) * 1000)))
        if ($waitMilliseconds -gt 0) { Start-Sleep -Milliseconds ([int]$waitMilliseconds) }
    }
} catch { $samplingError = Get-ReadError $_ }
finally { $writer.Dispose(); $watch.Stop() }
$ended = [DateTime]::UtcNow
$eventReports = @()
$channels = @(
    @{ name = 'System'; providers = @('Service Control Manager', 'Microsoft-Windows-DistributedCOM'); rcm = $false },
    @{ name = 'Application'; providers = @('Application Error', 'Windows Error Reporting', 'SideBySide'); rcm = $false },
    @{ name = 'Microsoft-Windows-CodeIntegrity/Operational'; providers = @(); rcm = $false },
    @{ name = 'Microsoft-Windows-TerminalServices-RemoteConnectionManager/Admin'; providers = @(); rcm = $true },
    @{ name = 'Microsoft-Windows-TerminalServices-RemoteConnectionManager/Operational'; providers = @(); rcm = $true }
)
$eventWriter = [IO.StreamWriter]::new([IO.FileStream]::new((Join-Path $out 'events.jsonl'), [IO.FileMode]::CreateNew, [IO.FileAccess]::Write, [IO.FileShare]::Read), [Text.UTF8Encoding]::new($false))
$eventWriter.AutoFlush = $true
try {
    foreach ($channel in $channels) {
        $status = [ordered]@{ log_name = $channel.name; status = 'not_attempted'; enabled_at_collection = $null; examined = 0; related = 0;
            max_events = 5000; query_cap_reached = $false; error = $null; event_conversion_errors = @() }
        try {
            $log = Get-WinEvent -ListLog $channel.name -ErrorAction Stop
            $status.enabled_at_collection = $log.IsEnabled
            $filter = @{ LogName = $channel.name; StartTime = $started; EndTime = $ended }
            if ($channel.providers.Count -gt 0) { $filter.ProviderName = $channel.providers }
            try {
                foreach ($event in Get-WinEvent -FilterHashtable $filter -Oldest -MaxEvents 5000 -ErrorAction Stop) {
                    $status.examined++
                    try {
                        $related = Convert-RelatedEvent $event $channel.name @($processIds) -RemoteConnectionManager:$channel.rcm
                        if ($null -ne $related) { $eventWriter.WriteLine(($related | ConvertTo-Json -Depth 10 -Compress)); $status.related++ }
                    } catch { $status.event_conversion_errors += Get-ReadError $_ }
                    finally { $event.Dispose() }
                }
                $status.query_cap_reached = $status.examined -eq 5000
                $status.status = if ($status.related -gt 0) { 'related_events_recorded' } else { 'no_related_events' }
            } catch {
                if ($_.FullyQualifiedErrorId -like 'NoMatchingEventsFound*') { $status.status = 'no_events_in_window' }
                else { $status.error = Get-ReadError $_; $status.status = $status.error.category }
            }
        } catch {
            if ($_.FullyQualifiedErrorId -like 'NoMatchingLogsFound*') { $status.status = 'log_not_found' }
            else { $status.error = Get-ReadError $_; $status.status = $status.error.category }
        }
        $eventReports += $status
    }
} finally { $eventWriter.Dispose() }
$summary = [ordered]@{ schema_version = 1; observer_pid = $PID; started_utc = $started.ToString('o'); ended_utc = $ended.ToString('o');
    requested_sampling_seconds = $Seconds; actual_sampling_seconds = $watch.Elapsed.TotalSeconds; sampling_error = $samplingError;
    counts = $counts; observed_service_process_ids = @($processIds | Sort-Object); event_channels = $eventReports;
    interpretation = @('An observed matching module proves presence at that sample only.',
        'One-second sampling can miss brief loads; no matching sample or event does not prove that Windows does not support the provider.',
        'Samples spanning a service PID change and failed module enumeration cannot establish module absence.',
        'Event correlation is by the RCM channel, fixed references or observed host PIDs; it is not proof of cause.',
        'Only matching DLL paths, event metadata, fixed reference tokens and diagnostic codes are exported; process command lines and event messages/XML are omitted.') }
Write-NewJson (Join-Path $out 'summary.json') $summary
Write-Output (Join-Path $out 'summary.json')
if ($null -ne $samplingError) { exit 1 }
