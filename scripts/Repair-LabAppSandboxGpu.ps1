#Requires -Version 7.0
[CmdletBinding()]
param(
    [Parameter(Mandatory)][Guid]$ExpectedVmId,
    [Parameter(Mandatory)][string]$GpuId,
    [Parameter(Mandatory)][string]$Out,
    [switch]$ResetAttachment
)
# Retry only this lab VM's configured GPU after the guest has finished booting.
# App Sandbox currently treats a failed startup GPU attachment as a warning.
$ErrorActionPreference='Stop'
Set-StrictMode -Version Latest
$principal=[Security.Principal.WindowsPrincipal]::new([Security.Principal.WindowsIdentity]::GetCurrent())
if(-not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)){throw 'Elevated PowerShell required'}
if($ExpectedVmId -eq [Guid]::Empty){throw 'A concrete VM runtime ID is required'}
if(Test-Path -LiteralPath $Out){throw 'Fresh result path required'}
. "$PSScriptRoot/LabEnvironment.ps1"
$vm=Invoke-LabAppSandboxApi /vms/ANYREMOTE-LAB
if(-not $vm.running -or $vm.state -ne 'online'){throw 'Wait for the lab guest agent to be online'}
if($vm.gpuMode -ne 1 -or $vm.gpuId -cne $GpuId){throw 'GPU selection differs from the lab configuration'}
$gpu=@(Get-VMHostPartitionableGpu | Where-Object Name -CEQ $GpuId)
if($gpu.Count -ne 1){throw 'Configured GPU is not partitionable on the host'}
Add-Type @'
using System;
using System.Runtime.InteropServices;
public sealed class LabGpuAttachment : IDisposable {
    IntPtr system;
    [DllImport("computecore.dll",CharSet=CharSet.Unicode)] static extern int HcsOpenComputeSystem(string id,uint access,out IntPtr system);
    [DllImport("computecore.dll")] static extern void HcsCloseComputeSystem(IntPtr system);
    [DllImport("computecore.dll")] static extern IntPtr HcsCreateOperation(IntPtr context,IntPtr callback);
    [DllImport("computecore.dll")] static extern void HcsCloseOperation(IntPtr operation);
    [DllImport("computecore.dll")] static extern int HcsWaitForOperationResult(IntPtr operation,uint timeout,out IntPtr result);
    [DllImport("computecore.dll",CharSet=CharSet.Unicode)] static extern int HcsGetComputeSystemProperties(IntPtr system,IntPtr operation,string query);
    [DllImport("computecore.dll",CharSet=CharSet.Unicode)] static extern int HcsModifyComputeSystem(IntPtr system,IntPtr operation,string settings,IntPtr identity);
    public LabGpuAttachment(){Marshal.ThrowExceptionForHR(HcsOpenComputeSystem("ANYREMOTE-LAB",0x10000000,out system));}
    string Call(string request,bool modify){
        IntPtr op=HcsCreateOperation(IntPtr.Zero,IntPtr.Zero),result=IntPtr.Zero;
        if(op==IntPtr.Zero)throw new InvalidOperationException("HCS operation allocation failed");
        try {
            Marshal.ThrowExceptionForHR(modify?HcsModifyComputeSystem(system,op,request,IntPtr.Zero):HcsGetComputeSystemProperties(system,op,request));
            int hr=HcsWaitForOperationResult(op,30000,out result);
            string doc=result==IntPtr.Zero?"":Marshal.PtrToStringUni(result);
            if(hr<0)throw new InvalidOperationException("HCS operation 0x"+hr.ToString("X8")+": "+doc);
            return doc;
        }finally{if(result!=IntPtr.Zero)Marshal.FreeCoTaskMem(result);HcsCloseOperation(op);}
    }
    public string Properties(){return Call("{}",false);}
    public string Modify(string request){return Call(request,true);}
    public void Dispose(){if(system!=IntPtr.Zero){HcsCloseComputeSystem(system);system=IntPtr.Zero;}}
}
'@
$channel=$null
$detached=$false
try {
    $channel=[LabGpuAttachment]::new()
    $before=$channel.Properties()|ConvertFrom-Json
    if([Guid]$before.RuntimeId -ne $ExpectedVmId){throw 'VM runtime identity changed'}
    if($ResetAttachment){
        $detach=@{ResourcePath='VirtualMachine/ComputeTopology/Gpu';RequestType='Update';Settings=@{AssignmentMode='Disabled'}}
        $null=$channel.Modify(($detach|ConvertTo-Json -Depth 5 -Compress))
        $detached=$true
    }
    $request=@{
        ResourcePath='VirtualMachine/ComputeTopology/Gpu';RequestType='Update'
        Settings=@{AssignmentMode='List';AssignmentRequest=@{$GpuId=65535};AllowVendorExtension=$true}
    }
    $result=$channel.Modify(($request|ConvertTo-Json -Depth 5 -Compress))
    @{success=$true;utc=[DateTime]::UtcNow.ToString('o');vm_id=$ExpectedVmId;gpu_id=$GpuId;reset_attachment=[bool]$ResetAttachment;detached=$detached;before=$before;result=$result}|
        ConvertTo-Json -Depth 8|Set-Content -LiteralPath $Out
}catch{
    @{success=$false;utc=[DateTime]::UtcNow.ToString('o');vm_id=$ExpectedVmId;gpu_id=$GpuId;reset_attachment=[bool]$ResetAttachment;detached=$detached;error=$_.ToString()}|
        ConvertTo-Json -Depth 5|Set-Content -LiteralPath $Out
    throw
}finally{if($channel){$channel.Dispose()}}
