# Interactive VM-only physical Shell click, used after locating the test icon
# in a fresh UIA snapshot/screenshot. Never run on the user's Host desktop.
param([Parameter(Mandatory)][int]$X,[Parameter(Mandatory)][int]$Y,[ValidateSet('left','right')][string]$Button='left')
$ErrorActionPreference='Stop'
if($env:COMPUTERNAME-cne'ANYREMOTE-LAB'){throw 'Dedicated VM only'}
Add-Type @'
using System;using System.Runtime.InteropServices;
public static class TrayVmPointer {
 [DllImport("user32.dll",SetLastError=true)] static extern bool SetCursorPos(int x,int y);
 [DllImport("user32.dll")] static extern void mouse_event(uint flags,uint x,uint y,uint data,UIntPtr extra);
 public static void Click(int x,int y,bool right) {
  if(!SetCursorPos(x,y))throw new System.ComponentModel.Win32Exception();
  mouse_event(right?8u:2u,0,0,0,UIntPtr.Zero);
  mouse_event(right?16u:4u,0,0,0,UIntPtr.Zero);
 }
}
'@
[TrayVmPointer]::Click($X,$Y,$Button-eq'right')
