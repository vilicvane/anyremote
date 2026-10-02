#Requires -Version 5.1
[CmdletBinding()]
param([Parameter(Mandatory)][string] $Out, [switch] $Launch)
$ErrorActionPreference = 'Stop'
if ($env:COMPUTERNAME -ne 'ANYREMOTE-LAB' -or [Diagnostics.Process]::GetCurrentProcess().SessionId -ne 2) {
    throw 'Dedicated lab interactive session required.'
}
Add-Type -AssemblyName UIAutomationClient
Add-Type -AssemblyName UIAutomationTypes
if ($Launch) { Start-Process 'ms-settings:display' }
$root = [Windows.Automation.AutomationElement]::RootElement
$rows = @()
$top = @()
$all = $root.FindAll([Windows.Automation.TreeScope]::Children, [Windows.Automation.Condition]::TrueCondition)
foreach ($w in $all) { $top += @{name=$w.Current.Name;id=$w.Current.AutomationId;process_id=$w.Current.ProcessId;hwnd=$w.Current.NativeWindowHandle} }
foreach ($p in @(Get-Process SystemSettings,ApplicationFrameHost -ErrorAction SilentlyContinue)) {
    $condition = [Windows.Automation.PropertyCondition]::new([Windows.Automation.AutomationElement]::ProcessIdProperty, $p.Id)
    $windows = $root.FindAll([Windows.Automation.TreeScope]::Children, $condition)
    foreach ($window in $windows) {
        $elements = $window.FindAll([Windows.Automation.TreeScope]::Descendants, [Windows.Automation.Condition]::TrueCondition)
        foreach ($element in $elements) {
            $c = $element.Current
            $value = $null
            $selection = $null
            try { $value = $element.GetCurrentPattern([Windows.Automation.ValuePattern]::Pattern).Current.Value } catch {}
            try { $selection = @($element.GetCurrentPattern([Windows.Automation.SelectionPattern]::Pattern).GetCurrentSelection() | ForEach-Object { $_.Current.Name }) } catch {}
            $rows += [ordered]@{name=$c.Name;id=$c.AutomationId;type=$c.ControlType.ProgrammaticName;enabled=$c.IsEnabled;offscreen=$c.IsOffscreen;value=$value;selection=$selection;rect=@($c.BoundingRectangle.X,$c.BoundingRectangle.Y,$c.BoundingRectangle.Width,$c.BoundingRectangle.Height);process_id=$p.Id}
        }
    }
}
[ordered]@{utc=[DateTime]::UtcNow.ToString('o');top=$top;elements=$rows} | ConvertTo-Json -Depth 6 | Set-Content -LiteralPath $Out -Encoding UTF8
