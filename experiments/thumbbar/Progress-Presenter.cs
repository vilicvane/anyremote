using System;
using System.Runtime.InteropServices;
using System.Windows.Forms;

[ComImport, Guid("EA1AFB91-9E28-4B86-90E9-9E9F8A5EEFAF"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
interface ILabTaskbar {
    [PreserveSig] int HrInit();
    [PreserveSig] int AddTab(IntPtr window);
    [PreserveSig] int DeleteTab(IntPtr window);
    [PreserveSig] int ActivateTab(IntPtr window);
    [PreserveSig] int SetActiveAlt(IntPtr window);
    [PreserveSig] int MarkFullscreenWindow(IntPtr window, [MarshalAs(UnmanagedType.Bool)] bool fullscreen);
    [PreserveSig] int SetProgressValue(IntPtr window, ulong completed, ulong total);
    [PreserveSig] int SetProgressState(IntPtr window, uint state);
}

public sealed class LabProgressForm : Form {
    [DllImport("user32.dll", CharSet=CharSet.Unicode)] static extern uint RegisterWindowMessage(string message);
    readonly uint readyMessage=RegisterWindowMessage("TaskbarButtonCreated");
    readonly ILabTaskbar taskbar=(ILabTaskbar)Activator.CreateInstance(Type.GetTypeFromCLSID(new Guid("56FDF344-FD6D-11D0-958A-006097C9A090")));
    public bool TaskbarIsReady {get; private set;}
    public uint AppliedState {get; private set;}
    public string AppliedValue {get; private set;}
    public event EventHandler TaskbarReady;
    bool nativeDisposed;

    public LabProgressForm() {Marshal.ThrowExceptionForHR(taskbar.HrInit());}
    protected override void WndProc(ref Message message) {
        base.WndProc(ref message);
        if(message.Msg==readyMessage) {TaskbarIsReady=true;TaskbarReady?.Invoke(this,EventArgs.Empty);}
    }
    public void Present(uint state, bool hasValue, ulong completed, ulong total) {
        if(!TaskbarIsReady) return;
        Marshal.ThrowExceptionForHR(taskbar.SetProgressState(Handle,0));
        if(hasValue) Marshal.ThrowExceptionForHR(taskbar.SetProgressValue(Handle,completed,total));
        Marshal.ThrowExceptionForHR(taskbar.SetProgressState(Handle,state));
        AppliedState=state;AppliedValue=hasValue ? completed+"/"+total : null;
    }
    protected override void Dispose(bool disposing) {
        if(disposing && !nativeDisposed) {Marshal.FinalReleaseComObject(taskbar);nativeDisposed=true;}
        base.Dispose(disposing);
    }
}
