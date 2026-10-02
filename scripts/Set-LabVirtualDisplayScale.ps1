#Requires -Version 5.1
[CmdletBinding()]
param(
    [Parameter(Mandatory)][ValidateSet('SelectVirtual','Scale','Minimize')][string] $Mode,
    [ValidateSet(150,200)][int] $Percent = 200,
    [Parameter(Mandatory)][string] $Out
)
$ErrorActionPreference = 'Stop'
if ($env:COMPUTERNAME -ne 'ANYREMOTE-LAB' -or [Diagnostics.Process]::GetCurrentProcess().SessionId -ne 2) { throw 'Lab session only.' }
if (Test-Path $Out) { throw 'Use a new report path.' }
Add-Type -AssemblyName UIAutomationClient
Add-Type -AssemblyName UIAutomationTypes
$report = [ordered]@{mode=$Mode;percent=$Percent;changed=$false;error=$null}
try {
    $root = [Windows.Automation.AutomationElement]::RootElement
    $settings = $null
    foreach ($p in @(Get-Process ApplicationFrameHost,SystemSettings -ErrorAction SilentlyContinue)) {
        $condition = [Windows.Automation.PropertyCondition]::new([Windows.Automation.AutomationElement]::ProcessIdProperty,$p.Id)
        foreach ($w in $root.FindAll([Windows.Automation.TreeScope]::Children,$condition)) {
            if ($w.Current.Name -eq 'Settings') { $settings=$w; break }
        }
        if ($null -ne $settings) { break }
    }
    if ($null -eq $settings) { throw 'Settings unavailable.' }
    if ($Mode -eq 'Minimize') {
        $settings.GetCurrentPattern([Windows.Automation.WindowPattern]::Pattern).SetWindowVisualState([Windows.Automation.WindowVisualState]::Minimized)
    } else {
        function ById([string]$id) {
            $c=[Windows.Automation.PropertyCondition]::new([Windows.Automation.AutomationElement]::AutomationIdProperty,$id)
            return $settings.FindFirst([Windows.Automation.TreeScope]::Descendants,$c)
        }
        # This experiment has verified DISPLAY1=Hyper-V, DISPLAY2=MttVDD via
        # EnumDisplayDevices. Refuse to operate if the observed UI topology differs.
        $first=ById 'Display1'; $virtual=ById 'Display2'; $third=ById 'Display3'
        if ($null -eq $first -or $null -eq $virtual -or $null -ne $third) { throw 'Expected two-display topology.' }
        if ($Mode -eq 'SelectVirtual') {
            $virtual.GetCurrentPattern([Windows.Automation.SelectionItemPattern]::Pattern).Select()
        } else {
            if (-not $virtual.GetCurrentPattern([Windows.Automation.SelectionItemPattern]::Pattern).Current.IsSelected) { throw 'Virtual display is not selected.' }
            $resolution=ById 'SystemSettings_Display_Resolution_ComboBox'
            $resolutionText=@($resolution.FindAll([Windows.Automation.TreeScope]::Descendants,[Windows.Automation.Condition]::TrueCondition)|ForEach-Object {$_.Current.Name}) -join ' '
            $report.resolution=$resolutionText
            if ($resolutionText -notmatch '3840.*2160') { throw 'Selected display is not the verified 4K virtual display.' }
            $combo=ById 'SystemSettings_Display_Scaling_ItemSizeOverride_ComboBox'
            $combo.GetCurrentPattern([Windows.Automation.ExpandCollapsePattern]::Pattern).Expand()
            $items=$settings.FindAll([Windows.Automation.TreeScope]::Descendants,[Windows.Automation.PropertyCondition]::new([Windows.Automation.AutomationElement]::ControlTypeProperty,[Windows.Automation.ControlType]::ListItem))
            $options=@($items|Where-Object {$_.Current.Name -match ('^'+$Percent+'%(?: \(Recommended\))?$') -and -not $_.Current.IsOffscreen})
            if ($options.Count -ne 1) { throw 'Expected one visible scaling option.' }
            $options[0].GetCurrentPattern([Windows.Automation.SelectionItemPattern]::Pattern).Select()
            $report.changed=$true
        }
        $report.virtual_selected=$virtual.GetCurrentPattern([Windows.Automation.SelectionItemPattern]::Pattern).Current.IsSelected
    }
} catch { $report.error=$_.Exception.Message }
$report|ConvertTo-Json -Depth 5|Set-Content -LiteralPath $Out -Encoding UTF8
if ($report.error) { exit 1 }
