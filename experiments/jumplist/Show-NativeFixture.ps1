param([Parameter(Mandatory)][string]$AppId,[Parameter(Mandatory)][string]$Record)
$ErrorActionPreference='Stop'
if($env:COMPUTERNAME -cne 'ANYREMOTE-LAB'){throw 'Dedicated VM only'}
if($AppId -notmatch '^AnyRemote\.Lab\.JumpList\.[0-9a-f]{32}$'){throw 'Owned AppID only'}
Add-Type -AssemblyName System.Windows.Forms,System.Drawing
Add-Type @'
using System.Runtime.InteropServices;
public static class JumpListIdentity {
 [DllImport("shell32.dll",CharSet=CharSet.Unicode)]public static extern int SetCurrentProcessExplicitAppUserModelID(string id);
}
'@
$hr=[JumpListIdentity]::SetCurrentProcessExplicitAppUserModelID($AppId)
if($hr-lt0){throw "AppID failed: $hr"}
$form=[Windows.Forms.Form]::new();$form.Text='AnyRemote Jump List fixture';$form.ClientSize=[Drawing.Size]::new(430,180)
$label=[Windows.Forms.Label]::new();$label.Text='This VM taskbar button uses the previously published Jump List.';$label.SetBounds(15,15,390,140);$form.Controls.Add($label)
$form.add_Shown({@{pid=$PID;start_ticks=(Get-Process -Id $PID).StartTime.ToUniversalTime().Ticks;hwnd=$form.Handle.ToInt64();app_id=$AppId}|ConvertTo-Json|Set-Content -LiteralPath $Record})
[Windows.Forms.Application]::Run($form)
