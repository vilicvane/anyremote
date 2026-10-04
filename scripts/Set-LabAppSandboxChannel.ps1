#Requires -Version 7.0
[CmdletBinding()]
param(
    [Parameter(Mandatory)][Guid]$ExpectedVmId,
    [Parameter(Mandatory)][ValidatePattern('^S-1-5-21-[0-9-]+$')][string]$ClientSid,
    [Parameter(Mandatory)][string]$Out,
    [switch]$Remove
)
# HCS isolates its per-VM service table from the ordinary Hyper-V registry.
# Update only AnyRemote's service; leave App Sandbox's six channels untouched.
$ErrorActionPreference='Stop'
Set-StrictMode -Version Latest
$principal=[Security.Principal.WindowsPrincipal]::new([Security.Principal.WindowsIdentity]::GetCurrent())
if(-not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)){throw 'Elevated PowerShell required'}
if($ExpectedVmId -eq [Guid]::Empty){throw 'A concrete VM runtime ID is required'}
if(Test-Path -LiteralPath $Out){throw 'Fresh result path required'}
$null=[Security.Principal.SecurityIdentifier]::new($ClientSid)
Add-Type @'
using System;
using System.Runtime.InteropServices;
public sealed class LabHcsChannel : IDisposable {
    IntPtr system;
    [DllImport("computecore.dll", CharSet=CharSet.Unicode)] static extern int HcsOpenComputeSystem(string id,uint access,out IntPtr system);
    [DllImport("computecore.dll")] static extern void HcsCloseComputeSystem(IntPtr system);
    [DllImport("computecore.dll")] static extern IntPtr HcsCreateOperation(IntPtr context,IntPtr callback);
    [DllImport("computecore.dll")] static extern void HcsCloseOperation(IntPtr operation);
    [DllImport("computecore.dll")] static extern int HcsWaitForOperationResult(IntPtr operation,uint timeout,out IntPtr result);
    [DllImport("computecore.dll",CharSet=CharSet.Unicode)] static extern int HcsGetComputeSystemProperties(IntPtr system,IntPtr operation,string query);
    [DllImport("computecore.dll",CharSet=CharSet.Unicode)] static extern int HcsModifyComputeSystem(IntPtr system,IntPtr operation,string settings,IntPtr identity);
    public LabHcsChannel(){Marshal.ThrowExceptionForHR(HcsOpenComputeSystem("ANYREMOTE-LAB",0x10000000,out system));}
    string Call(string request,bool modify){
        IntPtr operation=HcsCreateOperation(IntPtr.Zero,IntPtr.Zero),result=IntPtr.Zero;
        if(operation==IntPtr.Zero)throw new InvalidOperationException("HCS operation allocation failed");
        try {
            Marshal.ThrowExceptionForHR(modify?HcsModifyComputeSystem(system,operation,request,IntPtr.Zero):HcsGetComputeSystemProperties(system,operation,request));
            int hr=HcsWaitForOperationResult(operation,30000,out result);
            string doc=result==IntPtr.Zero?"":Marshal.PtrToStringUni(result);
            if(hr<0)throw new InvalidOperationException("HCS operation 0x"+hr.ToString("X8")+": "+doc+"; inspect state before retrying");
            return doc;
        }finally{if(result!=IntPtr.Zero)Marshal.FreeCoTaskMem(result);HcsCloseOperation(operation);}
    }
    public string Properties(){return Call("{}",false);}
    public string Modify(string request){return Call(request,true);}
    public void Dispose(){if(system!=IntPtr.Zero){HcsCloseComputeSystem(system);system=IntPtr.Zero;}}
}
'@
$channel=$null
try {
    $channel=[LabHcsChannel]::new()
    $properties=$channel.Properties()|ConvertFrom-Json
    if([Guid]$properties.RuntimeId -ne $ExpectedVmId){throw 'VM runtime identity changed'}
    $service='b8f17f92-eba9-4ed8-871f-93601ed34276'
    $request=@{
        ResourcePath="VirtualMachine/Devices/HvSocket/HvSocketConfig/ServiceTable/$service"
        RequestType=if($Remove){'Remove'}else{'Update'}
    }
    if(-not $Remove){
        # These descriptors protect HOST endpoints, not the guest process token.
        $sddl="D:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;FA;;;$ClientSid)"
        $request.Settings=@{BindSecurityDescriptor=$sddl;ConnectSecurityDescriptor=$sddl;AllowWildcardBinds=$false;Disabled=$false}
    }
    $result=$channel.Modify(($request|ConvertTo-Json -Depth 5 -Compress))
    @{success=$true;utc=[DateTime]::UtcNow.ToString('o');vm_id=$ExpectedVmId;service=$service;removed=[bool]$Remove;client_sid=$ClientSid;result=$result}|
        ConvertTo-Json -Depth 5|Set-Content -LiteralPath $Out
}catch{
    @{success=$false;utc=[DateTime]::UtcNow.ToString('o');error=$_.ToString()}|ConvertTo-Json|Set-Content -LiteralPath $Out
    throw
}finally{if($channel){$channel.Dispose()}}
