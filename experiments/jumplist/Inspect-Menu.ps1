# Run only while this experiment owns VM input. Never operates Host input.
param([ValidateSet('snapshot','open','invoke-alpha','escape')][string]$Action='snapshot',[string]$AppId)
$ErrorActionPreference='Stop'
if($env:COMPUTERNAME -cne 'ANYREMOTE-LAB'){throw 'Dedicated VM only'}
Add-Type -AssemblyName UIAutomationClient,UIAutomationTypes
Add-Type @'
using System;using System.Runtime.InteropServices;
public static class JumpListInput {
 [DllImport("user32.dll")]public static extern bool SetCursorPos(int x,int y);
 [DllImport("user32.dll")]public static extern void mouse_event(uint flags,uint dx,uint dy,uint data,UIntPtr extra);
 [DllImport("user32.dll")]public static extern void keybd_event(byte vk,byte scan,uint flags,UIntPtr extra);
}
'@
$root=[Windows.Automation.AutomationElement]::RootElement
if($Action-eq'escape'){
 [JumpListInput]::keybd_event(27,0,0,[UIntPtr]::Zero);[JumpListInput]::keybd_event(27,0,2,[UIntPtr]::Zero);return
}
if($Action-eq'open'){
 if($AppId-notmatch'^AnyRemote\.Lab\.JumpList\.[0-9a-f]{32}$'){throw 'Owned AppID only'}
 $condition=[Windows.Automation.PropertyCondition]::new([Windows.Automation.AutomationElement]::AutomationIdProperty,('Appid: '+$AppId))
 $button=$root.FindFirst([Windows.Automation.TreeScope]::Descendants,$condition)
 if(-not$button){throw 'Owned taskbar button not found'}
 $rect=$button.Current.BoundingRectangle
 if($rect.IsEmpty -or $button.Current.IsOffscreen){throw 'Owned taskbar button is offscreen'}
 $null=[JumpListInput]::SetCursorPos([int]($rect.X+$rect.Width/2),[int]($rect.Y+$rect.Height/2))
 [JumpListInput]::mouse_event(8,0,0,0,[UIntPtr]::Zero);[JumpListInput]::mouse_event(16,0,0,0,[UIntPtr]::Zero)
 @{name=$button.Current.Name;automation_id=$button.Current.AutomationId;rect=@($rect.X,$rect.Y,$rect.Width,$rect.Height)};return
}
if($Action-eq'invoke-alpha'){
 $condition=[Windows.Automation.PropertyCondition]::new([Windows.Automation.AutomationElement]::NameProperty,'打开 Alpha v2')
 $items=$root.FindAll([Windows.Automation.TreeScope]::Descendants,$condition)
 foreach($item in $items){
  $pattern=$null
  if(-not$item.Current.IsOffscreen -and $item.TryGetCurrentPattern([Windows.Automation.InvokePattern]::Pattern,[ref]$pattern)){$name=$item.Current.Name;$pattern.Invoke();@{invoked=$true;name=$name};return}
 }
 throw 'No visible Alpha menu item with InvokePattern'
}
$walker=[Windows.Automation.TreeWalker]::RawViewWalker
$rows=[Collections.Generic.List[object]]::new()
function Walk($element,[int]$Depth){
 if($Depth-gt18 -or $rows.Count-gt4000){return}
 try {
  $c=$element.Current;$r=$c.BoundingRectangle
  $rows.Add(@{name=$c.Name;class=$c.ClassName;automation_id=$c.AutomationId;offscreen=$c.IsOffscreen;type=$c.ControlType.ProgrammaticName;rect=@($r.X,$r.Y,$r.Width,$r.Height);depth=$Depth})
  $child=$walker.GetFirstChild($element)
  while($child){Walk $child ($Depth+1);$child=$walker.GetNextSibling($child)}
 }catch{}
}
Walk $root 0
$rows
