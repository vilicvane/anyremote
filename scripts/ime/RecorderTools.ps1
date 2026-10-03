if($env:COMPUTERNAME -ne 'ANYREMOTE-LAB'){throw 'VM only'}
Add-Type @'
using System;using System.Runtime.InteropServices;using System.Text;
public static class ImeDiagnostic{
 [StructLayout(LayoutKind.Sequential)]struct Data{public UIntPtr Kind;public uint Size;public IntPtr Bytes;}
 [DllImport("user32.dll")]static extern uint GetWindowThreadProcessId(IntPtr h,out uint p);
 [DllImport("user32.dll",CharSet=CharSet.Unicode)]static extern int GetClassNameW(IntPtr h,StringBuilder name,int n);
 [DllImport("user32.dll",SetLastError=true)]static extern IntPtr SendMessageTimeoutW(IntPtr h,uint m,UIntPtr w,IntPtr l,uint flags,uint timeout,out UIntPtr result);
 public static bool Send(long hwnd,uint pid,string json){uint actual;GetWindowThreadProcessId(new IntPtr(hwnd),out actual);var name=new StringBuilder(128);GetClassNameW(new IntPtr(hwnd),name,128);if(actual!=pid||name.ToString()!="AnyRemoteAppClient")throw new Exception("Client identity mismatch");var bytes=Encoding.UTF8.GetBytes(json);var data=Marshal.AllocHGlobal(bytes.Length);var packet=Marshal.AllocHGlobal(Marshal.SizeOf<Data>());try{Marshal.Copy(bytes,0,data,bytes.Length);Marshal.StructureToPtr(new Data{Kind=new UIntPtr(0x41524337),Size=(uint)bytes.Length,Bytes=data},packet,false);UIntPtr result;if(SendMessageTimeoutW(new IntPtr(hwnd),0x4a,UIntPtr.Zero,packet,3,8000,out result)==IntPtr.Zero)throw new Exception("Client diagnostic deadline");return result.ToUInt64()==1;}finally{Marshal.FreeHGlobal(packet);Marshal.FreeHGlobal(data);}}
}
'@
$script:client=Get-Content (Join-Path $env:TEMP 'ime-recorder.json') -Raw|ConvertFrom-Json
function ClientState {$path=$script:client.out+'\client-status.json';$stream=[IO.File]::Open($path,[IO.FileMode]::Open,[IO.FileAccess]::Read,([IO.FileShare]::ReadWrite -bor [IO.FileShare]::Delete));try{$reader=[IO.StreamReader]::new($stream);$reader.ReadToEnd()|ConvertFrom-Json}finally{if($reader){$reader.Dispose()}else{$stream.Dispose()}}}
function Diagnostic([string]$action,[int]$language=0,[int]$key=0){
 $v=ClientState
 $data=@{action=$action;language=$language;key=$key;source_pid=$v.source_pid;source_hwnd=$v.source_hwnd;commit_id=[Guid]::NewGuid().ToString('N');utf16=@()}|ConvertTo-Json -Compress
 if(-not [ImeDiagnostic]::Send($client.hwnd,$client.pid,$data)){throw ('Diagnostic refused '+$action)}
}
function WaitLocal([scriptblock]$condition){
 $w=[IO.FileSystemWatcher]::new($client.out,'client-status.json');$w.EnableRaisingEvents=$true;$deadline=[DateTime]::UtcNow.AddSeconds(8)
 try{while($true){$v=ClientState;if(& $condition $v){return $v};$left=[int]($deadline-[DateTime]::UtcNow).TotalMilliseconds;if($left -le 0){throw ('Local IME deadline: '+($v.local_ime|ConvertTo-Json -Compress))};$null=$w.WaitForChanged([IO.WatcherChangeTypes]::All,$left)}}finally{$w.Dispose()}
}
