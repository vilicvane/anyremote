if($env:COMPUTERNAME -ne 'ANYREMOTE-LAB'){throw 'VM only'}
Add-Type @"
using System;using System.Runtime.InteropServices;
public static class TsfFocus {
 [StructLayout(LayoutKind.Sequential)]struct Mouse {public int x,y;public uint data,flags,time;public UIntPtr extra;}
  [StructLayout(LayoutKind.Sequential)]struct Key {public ushort vk,scan;public uint flags,time;public UIntPtr extra;}
 [StructLayout(LayoutKind.Explicit,Size=40)]struct Input {[FieldOffset(0)]public uint type;[FieldOffset(8)]public Mouse mouse;[FieldOffset(8)]public Key key;}
 [DllImport("user32.dll",CharSet=CharSet.Unicode)]static extern IntPtr SendMessageW(IntPtr h,uint m,IntPtr w,System.Text.StringBuilder text);
 public static string ReadText(long hwnd){var s=new System.Text.StringBuilder(8192);SendMessageW(new IntPtr(hwnd),0xD,new IntPtr(s.Capacity),s);return s.ToString();}
 [DllImport("user32.dll")]static extern uint MapVirtualKeyW(uint key,uint mode);
 public static void PressKey(ushort vk){var a=new[]{new Input{type=1,key=new Key{vk=vk,scan=(ushort)MapVirtualKeyW(vk,0)}},new Input{type=1,key=new Key{vk=vk,scan=(ushort)MapVirtualKeyW(vk,0),flags=2}}};if(SendInput(2,a,40)!=2)throw new Exception("Key rejected");}
 public static void Text(string text){var items=new System.Collections.Generic.List<Input>();foreach(char c in text){items.Add(new Input{type=1,key=new Key{scan=c,flags=4}});items.Add(new Input{type=1,key=new Key{scan=c,flags=6}});}var a=items.ToArray();if(SendInput((uint)a.Length,a,40)!=a.Length)throw new Exception("Unicode input failed");}
 [DllImport("user32.dll")]static extern bool IsWindowVisible(IntPtr h);
 [DllImport("user32.dll")]static extern bool SetForegroundWindow(IntPtr h);
 [DllImport("user32.dll")]static extern IntPtr GetForegroundWindow();
 [DllImport("user32.dll")]static extern bool SetCursorPos(int x,int y);
 [DllImport("user32.dll")]static extern uint SendInput(uint n,Input[] a,int size);
 [DllImport("user32.dll")]static extern uint GetWindowThreadProcessId(IntPtr h,out uint p);
 [DllImport("user32.dll")]static extern short GetAsyncKeyState(int k);
 [DllImport("user32.dll")]public static extern IntPtr SendMessageW(IntPtr h,uint m,IntPtr w,IntPtr l);
 [DllImport("user32.dll",CharSet=CharSet.Unicode)]public static extern IntPtr SendMessageW(IntPtr h,uint m,IntPtr w,string l);
 [DllImport("kernel32.dll")]static extern uint GetCurrentThreadId();
 [DllImport("user32.dll")]static extern bool AttachThreadInput(uint a,uint b,bool attach);
 public static void Click(long h,uint pid,int x,int y){uint actual;GetWindowThreadProcessId(new IntPtr(h),out actual);if(actual!=pid||!IsWindowVisible(new IntPtr(h)))throw new Exception("Target identity/visibility changed");foreach(var k in new[]{1,2,16,17,18})if(GetAsyncKeyState(k)<0)throw new Exception("Input already held");uint unused;uint currentThread=GetCurrentThreadId(),foregroundThread=GetWindowThreadProcessId(GetForegroundWindow(),out unused);bool attached=currentThread!=foregroundThread&&AttachThreadInput(currentThread,foregroundThread,true);try{SetForegroundWindow(new IntPtr(h));}finally{if(attached)AttachThreadInput(currentThread,foregroundThread,false);}SendMessageW(new IntPtr(h),0,IntPtr.Zero,IntPtr.Zero);if(GetForegroundWindow().ToInt64()!=h)throw new Exception("Activation denied");if(!SetCursorPos(x,y))throw new Exception("Cursor denied");var a=new[]{new Input{mouse=new Mouse{flags=2}},new Input{mouse=new Mouse{flags=4}}};if(SendInput(2,a,Marshal.SizeOf<Input>())!=2)throw new Exception("Input failed");}
}
"@
