using System;
using System.IO;
using System.Text;
using System.Threading;
using System.Diagnostics;
using System.ComponentModel;
using System.Runtime.InteropServices;
using System.Runtime.InteropServices.ComTypes;
using System.Text.Json;
using System.Collections.Concurrent;

[ComVisible(true), Guid("00000121-0000-0000-C000-000000000046"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
public interface IFixtureDropSource {
    [PreserveSig] int QueryContinueDrag([MarshalAs(UnmanagedType.Bool)] bool escape, uint keys);
    [PreserveSig] int GiveFeedback(uint effect);
}
[ComVisible(true), ClassInterface(ClassInterfaceType.None)]
public sealed class FixtureDropSource : IFixtureDropSource {
    int feedback;
    public int QueryContinueDrag(bool escape, uint keys) {
        int decision = ((escape && !OleFixture.IgnoreEscape) || OleFixture.Cancel) ? 0x40101 : (keys & 1) == 0 ? 0x40100 : 0;
        OleFixture.Log(new { kind="query_continue", escape, keys, decision, cancel=OleFixture.Cancel, ignored=OleFixture.IgnoreEscape, left_down=OleFixture.LeftDown });
        OleFixture.Snapshot("query_continue_ui");
        return decision;
    }
    public int GiveFeedback(uint effect) {
        if (Interlocked.Exchange(ref feedback, 1) == 0) OleFixture.Snapshot("first_feedback_ui");
        return 0x40102;
    }
}
[StructLayout(LayoutKind.Sequential)]
public struct FixtureOlePoint { public int X,Y; }
[ComVisible(true), Guid("00000122-0000-0000-C000-000000000046"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
public interface IFixtureDropTarget {
    [PreserveSig] int DragEnter([MarshalAs(UnmanagedType.Interface)] IDataObject data,uint keys,FixtureOlePoint point,ref uint effect);
    [PreserveSig] int DragOver(uint keys,FixtureOlePoint point,ref uint effect);
    [PreserveSig] int DragLeave();
    [PreserveSig] int Drop([MarshalAs(UnmanagedType.Interface)] IDataObject data,uint keys,FixtureOlePoint point,ref uint effect);
}
[ComVisible(true), ClassInterface(ClassInterfaceType.None)]
public sealed class FixtureDropTarget : IFixtureDropTarget {
    public static int DropCount;
    public static bool TextMatches;
    public int DragEnter(IDataObject data,uint keys,FixtureOlePoint point,ref uint effect) {
        effect=1; OleFixture.Log(new{kind="target_enter",keys,x=point.X,y=point.Y}); OleFixture.TargetEnters++; return 0;
    }
    public int DragOver(uint keys,FixtureOlePoint point,ref uint effect) { effect=1; return 0; }
    public int DragLeave() { OleFixture.Log(new{kind="target_leave"});return 0; }
    public int Drop(IDataObject data,uint keys,FixtureOlePoint point,ref uint effect) {
        Interlocked.Increment(ref DropCount);
        var format=new FORMATETC{cfFormat=13,dwAspect=DVASPECT.DVASPECT_CONTENT,lindex=-1,tymed=TYMED.TYMED_HGLOBAL};
        STGMEDIUM medium; data.GetData(ref format,out medium);
        try { IntPtr pointer=GlobalLock(medium.unionmember); if(pointer==IntPtr.Zero)throw new Win32Exception();
            try { TextMatches=Marshal.PtrToStringUni(pointer)=="AnyRemote owned OLE acceptance text"; }
            finally {GlobalUnlock(medium.unionmember);}
        } finally {ReleaseStgMedium(ref medium);}
        effect=1;OleFixture.Log(new{kind="target_drop",count=DropCount,keys,text_matches=TextMatches,x=point.X,y=point.Y});return 0;
    }
    [DllImport("kernel32.dll",SetLastError=true)]static extern IntPtr GlobalLock(IntPtr handle);
    [DllImport("kernel32.dll")]static extern bool GlobalUnlock(IntPtr handle);
    [DllImport("ole32.dll")]static extern void ReleaseStgMedium(ref STGMEDIUM medium);
}
[ComVisible(true), ClassInterface(ClassInterfaceType.None)]
public sealed class FixtureData : IDataObject {
    public static int GetDataCalls;
    static FORMATETC Format() { return new FORMATETC { cfFormat=13, dwAspect=DVASPECT.DVASPECT_CONTENT, lindex=-1, tymed=TYMED.TYMED_HGLOBAL }; }
    public void GetData(ref FORMATETC format, out STGMEDIUM medium) {
        if (QueryGetData(ref format) != 0) throw new COMException("Unsupported format", unchecked((int)0x80040064));
        Interlocked.Increment(ref GetDataCalls);
        byte[] bytes=Encoding.Unicode.GetBytes("AnyRemote owned OLE acceptance text\0");
        IntPtr memory=GlobalAlloc(2, (UIntPtr)bytes.Length);
        if (memory==IntPtr.Zero) throw new OutOfMemoryException();
        IntPtr pointer=GlobalLock(memory);
        if (pointer==IntPtr.Zero) { GlobalFree(memory); throw new Win32Exception(); }
        Marshal.Copy(bytes,0,pointer,bytes.Length); GlobalUnlock(memory);
        medium=new STGMEDIUM { tymed=TYMED.TYMED_HGLOBAL, unionmember=memory, pUnkForRelease=null };
    }
    public void GetDataHere(ref FORMATETC f, ref STGMEDIUM m) { throw new COMException("Unsupported", unchecked((int)0x80004001)); }
    public int QueryGetData(ref FORMATETC f) { return f.cfFormat==13 && (f.tymed & TYMED.TYMED_HGLOBAL)!=0 ? 0 : unchecked((int)0x80040064); }
    public int GetCanonicalFormatEtc(ref FORMATETC f, out FORMATETC o) { o=f; o.ptd=IntPtr.Zero; return 0x40130; }
    public void SetData(ref FORMATETC f, ref STGMEDIUM m, bool release) { throw new COMException("No writes", unchecked((int)0x80004001)); }
    public IEnumFORMATETC EnumFormatEtc(DATADIR direction) { if(direction!=DATADIR.DATADIR_GET) throw new COMException("Unsupported",unchecked((int)0x80004001)); return new FixtureFormats(Format()); }
    public int DAdvise(ref FORMATETC f, ADVF flags, IAdviseSink sink, out int connection) { connection=0; return unchecked((int)0x80040003); }
    public void DUnadvise(int connection) { throw new COMException("Unsupported",unchecked((int)0x80040003)); }
    public int EnumDAdvise(out IEnumSTATDATA e) { e=null; return unchecked((int)0x80040003); }
    [DllImport("kernel32.dll",SetLastError=true)] static extern IntPtr GlobalAlloc(uint flags,UIntPtr size);
    [DllImport("kernel32.dll",SetLastError=true)] static extern IntPtr GlobalLock(IntPtr handle);
    [DllImport("kernel32.dll")] static extern bool GlobalUnlock(IntPtr handle);
    [DllImport("kernel32.dll")] static extern IntPtr GlobalFree(IntPtr handle);
}
[ComVisible(true), ClassInterface(ClassInterfaceType.None)]
public sealed class FixtureFormats : IEnumFORMATETC {
    FORMATETC format; int position;
    public FixtureFormats(FORMATETC value) { format=value; }
    public int Next(int count, FORMATETC[] values, int[] fetched) { int n=0; if(count>0 && position==0) { values[0]=format; position=1; n=1; } if(fetched!=null && fetched.Length>0) fetched[0]=n; return n==count ? 0 : 1; }
    public int Skip(int count) { int old=position; position=1; return count<=1-old ? 0 : 1; }
    public int Reset() { position=0; return 0; }
    public void Clone(out IEnumFORMATETC copy) { var result=new FixtureFormats(format); result.position=position; copy=result; }
}
// An independent native oracle. Product input must arrive from another process;
// this fixture never sends successful-path pointer/key input itself.
public static class OleFixture {
    public static volatile bool Cancel, IgnoreEscape;
    public static int TargetEnters;
    public static bool LeftDown { get { return Held(1); } }
    static readonly object output = new object();
    static readonly ConcurrentQueue<string> commands = new ConcurrentQueue<string>();
    static readonly ManualResetEvent ready = new ManualResetEvent(false);
    static readonly ManualResetEvent rootReady = new ManualResetEvent(false);
    static readonly WndProc procedure = WindowProcedure;
    static readonly HookProc hookProcedure = MessageHook;
    static readonly HookProc callProcedure = CallHook;
    static readonly HookProc callReturnProcedure = CallReturnHook;
    static readonly FixtureDropTarget dropTarget = new FixtureDropTarget();
    static IntPtr source, sourceRoot, target, controller, hook, callHook, callReturnHook, delayedCapture;
    static uint uiThread, rootThread;
    static Thread rootWorker;
    static bool childThreadSource;
    static bool delayCancelMode, ordinaryCapture;
    static int cancelModeCalls;
    static int trial, dragResult, escapeDowns, escapeUps, mouseDowns, mouseUps, rightDowns, rightUps, moves, f24Downs, f24Ups;
    static uint effect;
    static bool active, returned, armed, emergency, registered, leftAtReturn, ownedLeft, ownedRight;
    static string failure;
    static long logSequence;
    const uint COMMAND = 0x8001;

    public static void Log(object data) {
        lock (output) {
            Console.WriteLine(JsonSerializer.Serialize(new {
                @event="ole_fixture", utc=DateTime.UtcNow.ToString("O"),
                pid=Environment.ProcessId, thread=GetCurrentThreadId(), sequence=++logSequence,
                qpc=Stopwatch.GetTimestamp(), qpc_frequency=Stopwatch.Frequency, trial, data
            }));
            Console.Out.Flush();
        }
    }

    static bool Held(int key) { return (GetAsyncKeyState(key) & 0x8000) != 0; }
    static string Class(IntPtr hwnd) {
        var name = new StringBuilder(256);
        if (hwnd != IntPtr.Zero) GetClassName(hwnd, name, name.Capacity);
        return name.ToString();
    }
    static int[] ClientPoint(IntPtr hwnd, int x, int y) {
        var point = new Point { X=x, Y=y };
        if (!IsWindow(hwnd) || !ClientToScreen(hwnd, ref point)) return null;
        return new[] { point.X, point.Y };
    }
    static object Hit(int[] position) {
        if (position == null) return null;
        IntPtr hwnd=WindowFromPoint(new Point { X=position[0], Y=position[1] });
        uint pid; uint thread=GetWindowThreadProcessId(hwnd, out pid);
        return new { hwnd=hwnd.ToInt64(), @class=Class(hwnd), pid, thread };
    }
    static object State() {
        var gui = new Gui { cbSize=(uint)Marshal.SizeOf<Gui>() };
        if (!GetGUIThreadInfo(uiThread, ref gui)) throw new Win32Exception();
        IntPtr capture=gui.capture, root=GetAncestor(capture, 2);
        uint owner; uint captureThread=GetWindowThreadProcessId(capture, out owner);
        uint sourcePid, rootPid;
        uint sourceThread=GetWindowThreadProcessId(source, out sourcePid);
        uint nativeRootThread=GetWindowThreadProcessId(sourceRoot, out rootPid);
        bool listed=false, messageOnly=false;
        EnumDesktopWindows(GetThreadDesktop(uiThread), (hwnd, unused) => {
            if (hwnd == capture) listed=true;
            return true;
        }, IntPtr.Zero);
        IntPtr next=IntPtr.Zero;
        for (int i=0; i<512; ++i) {
            next=FindWindowEx(new IntPtr(-3), next, null, null);
            if (next == IntPtr.Zero) break;
            if (next == capture) messageOnly=true;
        }
        return new {
            trial, pid=Environment.ProcessId, ui_thread=uiThread,
            source_root=sourceRoot.ToInt64(), source_root_thread=rootThread, child_thread_source=childThreadSource,
            source_parent=GetParent(source).ToInt64(), source_ancestor_root=GetAncestor(source,2).ToInt64(),
            source_pid=sourcePid, source_thread=sourceThread, root_alive=IsWindow(sourceRoot),
            root_pid=rootPid, root_native_thread=nativeRootThread,
            source=source.ToInt64(), source_alive=IsWindow(source), target=target.ToInt64(),
            target_alive=IsWindow(target), source_point=ClientPoint(source, 100, 120),
            target_point=ClientPoint(target, 100, 120), foreground=GetForegroundWindow().ToInt64(),
            source_hit=Hit(ClientPoint(source, 100, 120)), target_hit=Hit(ClientPoint(target, 100, 120)),
            focus=gui.focus.ToInt64(), capture=capture.ToInt64(), capture_class=Class(capture),
            capture_pid=owner, capture_thread=captureThread, parent=GetParent(capture).ToInt64(),
            root=root.ToInt64(), enum_desktop_capture=listed, message_only_capture=messageOnly,
            active, returned, armed, drag_result=dragResult, effect,
            drop_count=FixtureDropTarget.DropCount, text_matches=FixtureDropTarget.TextMatches,
            get_data_calls=FixtureData.GetDataCalls, target_enters=TargetEnters,
            ignore_escape=IgnoreEscape, emergency, escape_downs=escapeDowns, escape_ups=escapeUps,
            delay_cancelmode=delayCancelMode, cancel_mode_calls=cancelModeCalls, ordinary_capture=ordinaryCapture,
            mouse_downs=mouseDowns, mouse_ups=mouseUps, right_downs=rightDowns, right_ups=rightUps,
            moves, f24_downs=f24Downs, f24_ups=f24Ups, left_at_return=leftAtReturn,
            left_down=Held(1), right_down=Held(2), escape_down=Held(27), owned_left=ownedLeft, owned_right=ownedRight, error=failure
        };
    }
    public static void Snapshot(string stage) { Log(new { kind="snapshot", stage, state=State() }); }

    static IntPtr MessageHook(int code, UIntPtr removed, IntPtr pointer) {
        if (code >= 0 && removed != UIntPtr.Zero) {
            var message=Marshal.PtrToStructure<Message>(pointer);
            bool escape=(message.message == 0x100 || message.message == 0x101) && message.wparam.ToUInt64() == 27;
            if (escape && message.message == 0x100) escapeDowns++;
            if (escape && message.message == 0x101) escapeUps++;
            if (message.message == 0x201) mouseDowns++;
            if (message.message == 0x202) { mouseUps++; ownedLeft=false; }
            if (message.message == 0x204) { rightDowns++; ownedRight=active && Held(2); }
            if (message.message == 0x205) { rightUps++; ownedRight=false; }
            if (message.message == 0x200) moves++;
            if (message.message == 0x101 && message.wparam.ToUInt64() == 135) f24Ups++;
            if (message.message == 0x100 && message.wparam.ToUInt64() == 135) f24Downs++;
            if (escape || message.message == 0x201 || message.message == 0x202 || message.message == 0x204 || message.message == 0x205 || message.message == 0x1f ||
                (message.message == 0x200 && active) ||
                ((message.message == 0x100 || message.message == 0x101) && message.wparam.ToUInt64() == 135)) {
                Log(new { kind="native_message", hwnd=message.hwnd.ToInt64(),
                    message=message.message, wparam=message.wparam.ToUInt64(),
                    lparam=message.lparam.ToInt64(), active, left_down=Held(1), right_down=Held(2), emergency });
            }
        }
        return CallNextHookEx(hook, code, removed, pointer);
    }
    static IntPtr CallHook(int code, UIntPtr sent, IntPtr pointer) {
        if (code >= 0 && delayCancelMode && active) {
            var message=Marshal.PtrToStructure<CallMessage>(pointer);
            if (message.message == 0x1f && message.hwnd == GetCapture() &&
                ((ordinaryCapture && message.hwnd == controller) || Class(message.hwnd) == "CLIPBRDWNDCLASS")) {
                cancelModeCalls++;
                if (cancelModeCalls == 1) {
                    delayedCapture=message.hwnd;
                    Log(new { kind="mode_start", hwnd=message.hwnd.ToInt64(), delay_ms=300, left_down=Held(1), emergency });
                    // Deliberately block only this owned UI thread, longer than
                    // the former 200ms send timeout. Do not pump messages here.
                    Thread.Sleep(300);
                    Log(new { kind="mode_delay_end", hwnd=message.hwnd.ToInt64(), left_down=Held(1), emergency });
                }
            }
        }
        return CallNextHookEx(callHook, code, sent, pointer);
    }
    static IntPtr CallReturnHook(int code, UIntPtr sent, IntPtr pointer) {
        if (code >= 0 && delayCancelMode) {
            var message=Marshal.PtrToStructure<CallReturnMessage>(pointer);
            if (message.message == 0x1f && message.hwnd == delayedCapture)
                Log(new { kind="mode_end", hwnd=message.hwnd.ToInt64(), left_down=Held(1), emergency });
        }
        return CallNextHookEx(callReturnHook, code, sent, pointer);
    }

    static IntPtr MakeWindow(string title, int x, IntPtr parent) {
        return CreateWindowEx(0, "AnyRemoteOleAcceptance", title,
            parent == IntPtr.Zero ? 0x10CF0000u : 0u, x, 140, 620, 420,
            parent, IntPtr.Zero, GetModuleHandle(null), IntPtr.Zero);
    }
    static void CreateSource() {
        if (childThreadSource) {
            if (rootWorker == null) {
                rootWorker=new Thread(RootUi) { IsBackground=true, Name="ole-source-root" };
                rootWorker.SetApartmentState(ApartmentState.STA); rootWorker.Start();
                if (!rootReady.WaitOne(3000) || sourceRoot == IntPtr.Zero) throw new Exception("Owned source root did not start");
            }
            source=CreateWindowEx(0, "AnyRemoteOleAcceptance", "AnyRemote OLE source child",
                0x50000000, 0, 0, 604, 381, sourceRoot, IntPtr.Zero, GetModuleHandle(null), IntPtr.Zero);
        } else {
            source=MakeWindow("AnyRemote OLE source — owned test only", 140, IntPtr.Zero);
            sourceRoot=source; rootThread=uiThread;
        }
        if (source == IntPtr.Zero) throw new Win32Exception();
        ShowWindow(source, 5); UpdateWindow(source);
    }
    static void RootUi() {
        try {
            SetThreadDpiAwarenessContext(new IntPtr(-4));
            rootThread=GetCurrentThreadId();
            sourceRoot=MakeWindow("AnyRemote OLE source root — separate UI thread", 140, IntPtr.Zero);
            if (sourceRoot == IntPtr.Zero) throw new Win32Exception();
            ShowWindow(sourceRoot, 5); UpdateWindow(sourceRoot); rootReady.Set();
            Message message; int status;
            while ((status=GetMessage(out message, IntPtr.Zero, 0, 0)) > 0) {
                TranslateMessage(ref message); DispatchMessage(ref message);
            }
            if (status < 0) throw new Win32Exception();
        } catch (Exception error) { failure=error.ToString(); Log(new { kind="ui_error", error=failure }); rootReady.Set(); }
        finally { if (IsWindow(sourceRoot)) DestroyWindow(sourceRoot); }
    }
    static void Arm(bool ignore, bool delay, bool ordinary) {
        if (active || Held(1) || Held(2) || Held(27)) throw new InvalidOperationException("Arm requires no drag or physical buttons/Escape");
        if (!IsWindow(source)) CreateSource();
        trial++; armed=true; returned=false; Cancel=false; IgnoreEscape=ignore; emergency=false;
        delayCancelMode=delay; ordinaryCapture=ordinary; cancelModeCalls=0; delayedCapture=IntPtr.Zero;
        dragResult=unchecked((int)0x80004005); effect=0; leftAtReturn=false;
        escapeDowns=escapeUps=mouseDowns=mouseUps=rightDowns=rightUps=moves=f24Downs=f24Ups=TargetEnters=0;
        FixtureDropTarget.DropCount=0; FixtureDropTarget.TextMatches=false; FixtureData.GetDataCalls=0;
        Log(new { kind="before_reveal", state=State() });
        // The loopback viewer is another visible process and may cover the
        // target. Record that identity, then expose only this owned target.
        if (!SetWindowPos(target, IntPtr.Zero, 0, 0, 0, 0, 0x13)) throw new Win32Exception();
        SetForegroundWindow(sourceRoot); SetFocus(source);
    }
    static void HandleCommands() {
        string line;
        while (commands.TryDequeue(out line)) {
            long id=0;
            try {
                using (var document=JsonDocument.Parse(line)) {
                    var request=document.RootElement;
                    id=request.GetProperty("id").GetInt64();
                    string command=request.GetProperty("command").GetString();
                    switch (command) {
                        case "state": break;
                        case "arm":
                            JsonElement ignore, delay, ordinary;
                            Arm(request.TryGetProperty("ignore_escape", out ignore) && ignore.GetBoolean(),
                                request.TryGetProperty("delay_cancelmode", out delay) && delay.GetBoolean(),
                                request.TryGetProperty("ordinary_capture", out ordinary) && ordinary.GetBoolean());
                            break;
                        case "focus-source": SetForegroundWindow(sourceRoot); SetFocus(source); break;
                        case "focus-target": SetForegroundWindow(target); SetFocus(target); break;
                        case "destroy-source":
                            if (!active || !IsWindow(source)) throw new InvalidOperationException("A live active source is required");
                            if (!DestroyWindow(source)) throw new Win32Exception();
                            Log(new { kind="source_destroyed", state=State() });
                            break;
                        case "emergency-cancel":
                            emergency=true; Cancel=true;
                            Log(new { kind="emergency_private_cancel" });
                            if (ordinaryCapture && active) {
                                ReleaseOrdinaryCapture();
                                break;
                            }
                            // Wake only this thread's retained capture to re-query the
                            // private flag; never claim this as product cancellation.
                            var gui=new Gui { cbSize=(uint)Marshal.SizeOf<Gui>() };
                            if (GetGUIThreadInfo(uiThread, ref gui) && gui.capture != IntPtr.Zero)
                                PostMessage(gui.capture, 0x200, new UIntPtr(Held(1) ? 1u : 0u), IntPtr.Zero);
                            break;
                        case "emergency-up":
                            if (active) throw new InvalidOperationException("Never release into an active unproved drag");
                            emergency=true;
                            if (Held(1)) {
                                if (!ownedLeft) throw new InvalidOperationException("Fixture has not observed an owned physical DOWN");
                                var input=new Input { type=0, input=new InputUnion { mouse=new MouseInput { flags=4 } } };
                                if (SendInput(1, new[] { input }, Marshal.SizeOf<Input>()) != 1) throw new Win32Exception();
                            }
                            if (Held(2)) {
                                if (!ownedRight) throw new InvalidOperationException("Fixture has not observed an owned physical right DOWN");
                                var input=new Input { type=0, input=new InputUnion { mouse=new MouseInput { flags=16 } } };
                                if (SendInput(1, new[] { input }, Marshal.SizeOf<Input>()) != 1) throw new Win32Exception();
                            }
                            break;
                        case "quit":
                            if (active || Held(1) || Held(2)) throw new InvalidOperationException("Quit requires cleaned drag and buttons");
                            Log(new { kind="reply", id, ok=true, state=State() });
                            PostQuitMessage(0);
                            continue;
                        default: throw new InvalidOperationException("Unknown owned fixture command");
                    }
                    Log(new { kind="reply", id, ok=true, state=State() });
                }
            } catch (Exception error) { Log(new { kind="reply", id, ok=false, error=error.ToString() }); }
        }
    }
    static void ReleaseOrdinaryCapture() {
        if (GetCapture() != controller || !ReleaseCapture()) throw new Win32Exception();
        active=false; returned=true;
        Log(new { kind="capture_released", hwnd=controller.ToInt64(), left_down=Held(1), emergency });
    }
    static IntPtr WindowProcedure(IntPtr hwnd, uint message, UIntPtr wparam, IntPtr lparam) {
        try {
            if (hwnd == controller && message == COMMAND) { HandleCommands(); return IntPtr.Zero; }
            if (hwnd == controller && message == 0x1f && ordinaryCapture && active) {
                ReleaseOrdinaryCapture();
                return IntPtr.Zero;
            }
            if (hwnd == source && message == 0x201 && armed && !active) {
                armed=false; active=true; ownedLeft=Held(1);
                if (ordinaryCapture) {
                    SetCapture(controller);
                    if (GetCapture() != controller) throw new InvalidOperationException("Owned ordinary capture did not start");
                    Log(new { kind="capture_enter", left_down=Held(1), state=State() });
                    return IntPtr.Zero;
                }
                Log(new { kind="drag_enter", left_down=Held(1), state=State() });
                dragResult=DoDragDrop(new FixtureData(), new FixtureDropSource(), 1, out effect);
                leftAtReturn=Held(1); active=false; returned=true;
                Log(new { kind="drag_return", hresult=dragResult, effect,
                    left_down=leftAtReturn, drop_count=FixtureDropTarget.DropCount, emergency });
                return IntPtr.Zero;
            }
            if (message == 0x10) return IntPtr.Zero; // Lifetime is controlled by owned stdin commands.
        } catch (Exception error) { failure=error.ToString(); Log(new { kind="ui_error", error=failure }); }
        return DefWindowProc(hwnd, message, wparam, lparam);
    }
    static void Ui() {
        int ole=OleInitialize(IntPtr.Zero);
        try {
            if (ole < 0) Marshal.ThrowExceptionForHR(ole);
            SetThreadDpiAwarenessContext(new IntPtr(-4));
            uiThread=GetCurrentThreadId();
            var cls=new WindowClass { size=(uint)Marshal.SizeOf<WindowClass>(),
                procedure=Marshal.GetFunctionPointerForDelegate(procedure), instance=GetModuleHandle(null),
                cursor=LoadCursor(IntPtr.Zero, new IntPtr(32512)), background=new IntPtr(6), name="AnyRemoteOleAcceptance" };
            if (RegisterClassEx(ref cls) == 0) throw new Win32Exception();
            controller=MakeWindow("AnyRemote OLE command controller", 0, new IntPtr(-3));
            CreateSource();
            target=MakeWindow("AnyRemote memory-only OLE target", 820, IntPtr.Zero);
            if (controller == IntPtr.Zero || target == IntPtr.Zero) throw new Win32Exception();
            int result=RegisterDragDrop(target, dropTarget);
            if (result < 0) Marshal.ThrowExceptionForHR(result);
            registered=true;
            hook=SetWindowsHookEx(3, hookProcedure, IntPtr.Zero, uiThread);
            callHook=SetWindowsHookEx(4, callProcedure, IntPtr.Zero, uiThread);
            callReturnHook=SetWindowsHookEx(12, callReturnProcedure, IntPtr.Zero, uiThread);
            if (hook == IntPtr.Zero || callHook == IntPtr.Zero || callReturnHook == IntPtr.Zero) throw new Win32Exception();
            ShowWindow(target, 5); UpdateWindow(target); SetForegroundWindow(sourceRoot);
            Log(new { kind="ready", state=State() }); ready.Set();
            Message message;
            while ((result=GetMessage(out message, IntPtr.Zero, 0, 0)) > 0) {
                TranslateMessage(ref message); DispatchMessage(ref message);
            }
            if (result < 0) throw new Win32Exception();
        } catch (Exception error) { failure=error.ToString(); Log(new { kind="ui_error", error=failure }); ready.Set(); }
        finally {
            if (hook != IntPtr.Zero) UnhookWindowsHookEx(hook);
            if (callHook != IntPtr.Zero) UnhookWindowsHookEx(callHook);
            if (callReturnHook != IntPtr.Zero) UnhookWindowsHookEx(callReturnHook);
            if (registered) RevokeDragDrop(target);
            if (IsWindow(source)) DestroyWindow(source);
            if (IsWindow(target)) DestroyWindow(target);
            if (IsWindow(controller)) DestroyWindow(controller);
            if (rootWorker != null) {
                PostThreadMessage(rootThread, 0x12, UIntPtr.Zero, IntPtr.Zero);
                if (!rootWorker.Join(2000)) failure="Owned source root thread did not exit";
            }
            if (ole >= 0) OleUninitialize();
            Log(new { kind="closed", left_down=Held(1), right_down=Held(2), escape_down=Held(27), emergency, error=failure });
        }
    }
    public static void Run(bool useChildThreadSource) {
        if (Environment.MachineName != "ANYREMOTE-LAB" || Process.GetCurrentProcess().SessionId == 0)
            throw new InvalidOperationException("Dedicated interactive ANYREMOTE-LAB only");
        childThreadSource=useChildThreadSource;
        var ui=new Thread(Ui) { IsBackground=true, Name="ole-acceptance-sta" };
        ui.SetApartmentState(ApartmentState.STA); ui.Start();
        if (!ready.WaitOne(5000) || failure != null) throw new Exception(failure ?? "Fixture startup deadline");
        // The harness owns the lifetime. UI commands remain dispatchable inside
        // DoDragDrop's nested pump; no periodic native timers are used.
        var input=new Thread(() => {
            string line;
            while ((line=Console.ReadLine()) != null) {
                if (line.Length > 65536 || commands.Count >= 16) { Log(new { kind="command_overflow" }); return; }
                commands.Enqueue(line);
                if (!PostMessage(controller, COMMAND, UIntPtr.Zero, IntPtr.Zero)) return;
            }
        }) { IsBackground=true, Name="ole-acceptance-stdin" };
        input.Start(); ui.Join();
        if (failure != null) throw new Exception(failure);
    }

    [StructLayout(LayoutKind.Sequential)] struct Point { public int X,Y; }
    [StructLayout(LayoutKind.Sequential)] struct Rect { public int left,top,right,bottom; }
    [StructLayout(LayoutKind.Sequential)] struct Gui { public uint cbSize,flags; public IntPtr active,focus,capture,menu,move,caret; public Rect rect; }
    [StructLayout(LayoutKind.Sequential,CharSet=CharSet.Unicode)] struct WindowClass { public uint size,style; public IntPtr procedure; public int classExtra,windowExtra; public IntPtr instance,icon,cursor,background; public string menu,name; public IntPtr smallIcon; }
    [StructLayout(LayoutKind.Sequential)] struct Message { public IntPtr hwnd; public uint message; public UIntPtr wparam; public IntPtr lparam; public uint time; public Point point; public uint privateValue; }
    [StructLayout(LayoutKind.Sequential)] struct CallMessage { public IntPtr lparam; public UIntPtr wparam; public uint message; public IntPtr hwnd; }
    [StructLayout(LayoutKind.Sequential)] struct CallReturnMessage { public IntPtr result, lparam; public UIntPtr wparam; public uint message; public IntPtr hwnd; }
    [StructLayout(LayoutKind.Sequential)] struct MouseInput { public int dx,dy; public uint data,flags,time; public UIntPtr extra; }
    [StructLayout(LayoutKind.Explicit)] struct InputUnion { [FieldOffset(0)] public MouseInput mouse; }
    [StructLayout(LayoutKind.Sequential)] struct Input { public uint type; public InputUnion input; }
    delegate IntPtr WndProc(IntPtr hwnd,uint message,UIntPtr wparam,IntPtr lparam);
    delegate IntPtr HookProc(int code,UIntPtr wparam,IntPtr lparam);
    delegate bool EnumProc(IntPtr hwnd,IntPtr data);
    [DllImport("ole32.dll")] static extern int OleInitialize(IntPtr reserved);
    [DllImport("ole32.dll")] static extern void OleUninitialize();
    [DllImport("ole32.dll")] static extern int DoDragDrop([MarshalAs(UnmanagedType.Interface)] IDataObject data,[MarshalAs(UnmanagedType.Interface)] IFixtureDropSource source,uint effects,out uint effect);
    [DllImport("ole32.dll")] static extern int RegisterDragDrop(IntPtr hwnd,[MarshalAs(UnmanagedType.Interface)] IFixtureDropTarget target);
    [DllImport("ole32.dll")] static extern int RevokeDragDrop(IntPtr hwnd);
    [DllImport("kernel32.dll")] static extern uint GetCurrentThreadId();
    [DllImport("kernel32.dll",CharSet=CharSet.Unicode)] static extern IntPtr GetModuleHandle(string module);
    [DllImport("user32.dll",CharSet=CharSet.Unicode,SetLastError=true)] static extern ushort RegisterClassEx(ref WindowClass c);
    [DllImport("user32.dll",CharSet=CharSet.Unicode,SetLastError=true)] static extern IntPtr CreateWindowEx(uint ex,string cls,string name,uint style,int x,int y,int w,int h,IntPtr parent,IntPtr menu,IntPtr instance,IntPtr param);
    [DllImport("user32.dll")] static extern bool DestroyWindow(IntPtr hwnd);
    [DllImport("user32.dll")] static extern bool IsWindow(IntPtr hwnd);
    [DllImport("user32.dll")] static extern bool ShowWindow(IntPtr hwnd,int command);
    [DllImport("user32.dll")] static extern bool UpdateWindow(IntPtr hwnd);
    [DllImport("user32.dll")] static extern bool SetForegroundWindow(IntPtr hwnd);
    [DllImport("user32.dll")] static extern IntPtr SetFocus(IntPtr hwnd);
    [DllImport("user32.dll")] static extern IntPtr GetForegroundWindow();
    [DllImport("user32.dll")] static extern IntPtr LoadCursor(IntPtr instance,IntPtr name);
    [DllImport("user32.dll",CharSet=CharSet.Unicode)] static extern IntPtr DefWindowProc(IntPtr hwnd,uint message,UIntPtr wparam,IntPtr lparam);
    [DllImport("user32.dll")] static extern int GetMessage(out Message message,IntPtr hwnd,uint min,uint max);
    [DllImport("user32.dll")] static extern bool TranslateMessage(ref Message message);
    [DllImport("user32.dll")] static extern IntPtr DispatchMessage(ref Message message);
    [DllImport("user32.dll")] static extern void PostQuitMessage(int code);
    [DllImport("user32.dll",SetLastError=true)] static extern bool PostMessage(IntPtr hwnd,uint message,UIntPtr wparam,IntPtr lparam);
    [DllImport("user32.dll",SetLastError=true)] static extern bool PostThreadMessage(uint thread,uint message,UIntPtr wparam,IntPtr lparam);
    [DllImport("user32.dll",SetLastError=true)] static extern IntPtr SetWindowsHookEx(int kind,HookProc callback,IntPtr module,uint thread);
    [DllImport("user32.dll")] static extern bool UnhookWindowsHookEx(IntPtr hook);
    [DllImport("user32.dll")] static extern IntPtr CallNextHookEx(IntPtr hook,int code,UIntPtr wparam,IntPtr lparam);
    [DllImport("user32.dll",SetLastError=true)] static extern uint SendInput(uint count,Input[] input,int size);
    [DllImport("user32.dll")] static extern short GetAsyncKeyState(int key);
    [DllImport("user32.dll")] static extern bool ClientToScreen(IntPtr hwnd,ref Point point);
    [DllImport("user32.dll")] static extern IntPtr WindowFromPoint(Point point);
    [DllImport("user32.dll",SetLastError=true)] static extern bool SetWindowPos(IntPtr hwnd,IntPtr after,int x,int y,int width,int height,uint flags);
    [DllImport("user32.dll")] static extern IntPtr GetCapture();
    [DllImport("user32.dll")] static extern IntPtr SetCapture(IntPtr hwnd);
    [DllImport("user32.dll",SetLastError=true)] static extern bool ReleaseCapture();
    [DllImport("user32.dll")] static extern bool GetGUIThreadInfo(uint thread,ref Gui info);
    [DllImport("user32.dll")] static extern uint GetWindowThreadProcessId(IntPtr hwnd,out uint process);
    [DllImport("user32.dll")] static extern IntPtr GetParent(IntPtr hwnd);
    [DllImport("user32.dll")] static extern IntPtr GetAncestor(IntPtr hwnd,uint flags);
    [DllImport("user32.dll",CharSet=CharSet.Unicode)] static extern int GetClassName(IntPtr hwnd,StringBuilder text,int length);
    [DllImport("user32.dll")] static extern IntPtr GetThreadDesktop(uint thread);
    [DllImport("user32.dll")] static extern bool EnumDesktopWindows(IntPtr desktop,EnumProc callback,IntPtr param);
    [DllImport("user32.dll",CharSet=CharSet.Unicode)] static extern IntPtr FindWindowEx(IntPtr parent,IntPtr after,string cls,string title);
    [DllImport("user32.dll")] static extern IntPtr SetThreadDpiAwarenessContext(IntPtr context);
}
