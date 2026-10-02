#Requires -Version 5.1
[CmdletBinding()]
param(
    [ValidateSet('Expand','Select','Minimize')][string] $Mode = 'Expand',
    [ValidateSet(100,125,150)][int] $Percent = 100,
    [Parameter(Mandatory)][string] $Out
)
$ErrorActionPreference = 'Stop'
if ($env:COMPUTERNAME -ne 'ANYREMOTE-LAB' -or [Diagnostics.Process]::GetCurrentProcess().SessionId -ne 2) {
    throw 'Dedicated lab interactive session required.'
}
if (Test-Path -LiteralPath $Out) { throw 'Use a new result path.' }
Add-Type -AssemblyName UIAutomationClient
Add-Type -AssemblyName UIAutomationTypes
$report = [ordered]@{mode=$Mode;requested_percent=$Percent;utc=[DateTime]::UtcNow.ToString('o');selected=$false;error=$null;items=@()}
try {
    $root = [Windows.Automation.AutomationElement]::RootElement
    $settings = $null
    foreach ($p in @(Get-Process ApplicationFrameHost,SystemSettings -ErrorAction SilentlyContinue)) {
        $condition = [Windows.Automation.PropertyCondition]::new([Windows.Automation.AutomationElement]::ProcessIdProperty, $p.Id)
        $windows = $root.FindAll([Windows.Automation.TreeScope]::Children, $condition)
        foreach ($w in $windows) { if ($w.Current.Name -eq 'Settings') { $settings = $w; break } }
        if ($null -ne $settings) { break }
    }
    if ($null -eq $settings) { throw 'Display Settings window unavailable.' }
    if ($Mode -eq 'Minimize') {
        $settings.GetCurrentPattern([Windows.Automation.WindowPattern]::Pattern).SetWindowVisualState([Windows.Automation.WindowVisualState]::Minimized)
        $report.minimized = $true
        $report | ConvertTo-Json -Depth 6 | Set-Content -LiteralPath $Out -Encoding UTF8
        return
    }
    $id = 'SystemSettings_Display_Scaling_ItemSizeOverride_ComboBox'
    $condition = [Windows.Automation.PropertyCondition]::new([Windows.Automation.AutomationElement]::AutomationIdProperty, $id)
    $combo = $settings.FindFirst([Windows.Automation.TreeScope]::Descendants, $condition)
    if ($null -eq $combo -or -not $combo.Current.IsEnabled) { throw 'Observed Scale control unavailable.' }
    $report.before = @($combo.FindAll([Windows.Automation.TreeScope]::Descendants,[Windows.Automation.Condition]::TrueCondition) | ForEach-Object { $_.Current.Name })
    $combo.GetCurrentPattern([Windows.Automation.ExpandCollapsePattern]::Pattern).Expand()
    $items = $settings.FindAll([Windows.Automation.TreeScope]::Descendants, [Windows.Automation.PropertyCondition]::new([Windows.Automation.AutomationElement]::ControlTypeProperty,[Windows.Automation.ControlType]::ListItem))
    foreach ($item in $items) { $report.items += @{name=$item.Current.Name;id=$item.Current.AutomationId;offscreen=$item.Current.IsOffscreen} }
    if ($Mode -eq 'Select') {
        $matches = @($items | Where-Object { $_.Current.Name -match ('^' + $Percent + '%(?: \(Recommended\))?$') -and -not $_.Current.IsOffscreen })
        if ($matches.Count -ne 1) { throw 'Expected one visible scale option.' }
        $matches[0].GetCurrentPattern([Windows.Automation.SelectionItemPattern]::Pattern).Select()
        $report.selected = $true
    }
} catch { $report.error = $_.Exception.Message }
$report | ConvertTo-Json -Depth 6 | Set-Content -LiteralPath $Out -Encoding UTF8
if ($report.error) { exit 1 }
