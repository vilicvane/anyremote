// Run only on a dedicated input desktop. A, B and the refusal surface are separate processes.
using System;
using System.Diagnostics;
using System.Drawing;
using System.IO;
using System.Runtime.InteropServices;
using System.Threading;
using System.Windows.Forms;

internal static class NativeDragRouting
{
    internal static string DirectoryPath;
    internal static string Role;
    private static bool ownsOutput;
    internal const string Token = "AnyRemote native reference text";
    private const int LeftDown = 2, LeftUp = 4;
    internal const int WindowMove = 0x200, WindowLeftDown = 0x201, WindowLeftUp = 0x202, WindowDoubleClick = 0x203;
    [StructLayout(LayoutKind.Sequential)]
    private struct MouseInput { public int X, Y; public uint Data, Flags, Time; public UIntPtr Extra; }
    [StructLayout(LayoutKind.Sequential)]
    private struct Input { public uint Type; public MouseInput Mouse; }
    [StructLayout(LayoutKind.Sequential)]
    private struct Gui {
        public uint Size, Flags; public IntPtr Active, Focus, Capture, Menu, MoveSize, Caret;
        public int Left, Top, Right, Bottom;
    }
    [DllImport("user32.dll")] private static extern bool SetProcessDpiAwarenessContext(IntPtr context);
    [DllImport("user32.dll")] private static extern IntPtr WindowFromPoint(Point p);
    [DllImport("user32.dll")] private static extern uint GetWindowThreadProcessId(IntPtr hwnd, out uint pid);
    [DllImport("user32.dll")] private static extern bool GetGUIThreadInfo(uint thread, ref Gui info);
    [DllImport("user32.dll")] internal static extern IntPtr GetCapture();
    [DllImport("user32.dll")] internal static extern IntPtr SetCapture(IntPtr hwnd);
    [DllImport("user32.dll")] internal static extern bool ReleaseCapture();
    [DllImport("user32.dll")] private static extern short GetAsyncKeyState(int key);
    [DllImport("user32.dll")] private static extern int GetSystemMetrics(int index);
    [DllImport("user32.dll")] private static extern uint SendInput(uint count, Input[] input, int size);
    [DllImport("user32.dll")] private static extern IntPtr GetForegroundWindow();
    [StructLayout(LayoutKind.Sequential)] private struct Rect { public int Left, Top, Right, Bottom; }
    [DllImport("user32.dll")] private static extern bool GetWindowRect(IntPtr hwnd, out Rect rect);
    [DllImport("user32.dll")] private static extern bool SetWindowPos(IntPtr hwnd, IntPtr after, int x, int y, int w, int h, uint flags);
    [DllImport("user32.dll")] private static extern bool IsChild(IntPtr parent, IntPtr child);
    [DllImport("user32.dll")] private static extern IntPtr GetAncestor(IntPtr hwnd, uint flags);
    [DllImport("user32.dll")] private static extern IntPtr GetWindow(IntPtr hwnd, uint command);

    // Observe only this fixture's source GUI thread. A marker after DoDragDrop
    // distinguishes a drained event stream from an observer that never ran.
    private sealed class SourceEvents : IDisposable {
        private delegate void Callback(IntPtr hook, uint kind, IntPtr window, int obj, int child, uint thread, uint time);
        [DllImport("user32.dll")] private static extern IntPtr SetWinEventHook(uint first,uint last,IntPtr module,
            Callback callback,uint process,uint thread,uint flags);
        [DllImport("user32.dll")] private static extern bool UnhookWinEvent(IntPtr hook);
        [DllImport("user32.dll")] private static extern void NotifyWinEvent(uint kind,IntPtr window,int obj,int child);
        private readonly Callback callback;
        private readonly IntPtr hook;
        private const uint DescriptionChanged = 0x800d;
        internal SourceEvents(IntPtr source) {
            uint process;
            uint thread = GetWindowThreadProcessId(source,out process);
            callback = delegate(IntPtr unused,uint kind,IntPtr hwnd,int obj,int child,uint tid,uint time) {
                if (kind == DescriptionChanged && hwnd == source && obj == -4 && child == 91) Log("event-fence");
                else if (kind == 8 || kind == 9 || (kind >= 0x8021 && kind <= 0x8026))
                    Log("winevent-" + kind.ToString("X") + (hwnd == source ? "-source" : "-other"));
            };
            Check(thread != 0 && process == Process.GetCurrentProcess().Id, "unexpected source event scope");
            hook = SetWinEventHook(8,0x8026,IntPtr.Zero,callback,process,thread,0);
            Check(hook != IntPtr.Zero, "cannot observe fixture source thread");
        }
        internal static void Fence(IntPtr source) { NotifyWinEvent(DescriptionChanged,source,-4,91); }
        public void Dispose() { Check(UnhookWinEvent(hook),"source observer teardown"); GC.KeepAlive(callback); }
    }

    internal static string PathFor(string name) { return Path.Combine(DirectoryPath, name); }
    internal static void Check(bool value, string message) { if (!value) throw new InvalidOperationException(message); }
    private static string Read(string name) {
        using (var f = new FileStream(PathFor(name), FileMode.Open, FileAccess.Read, FileShare.ReadWrite))
        using (var r = new StreamReader(f)) return r.ReadToEnd();
    }
    internal static string Trial() { return Read("trial.txt").Trim(); }
    internal static void Log(string kind) {
        string entry = Stopwatch.GetTimestamp() + "|" + Trial() + "|" + kind + Environment.NewLine;
        File.AppendAllText(PathFor(Role + ".log"), entry);
    }
    private static int Count(string role, string trial, string kind) {
        if (!File.Exists(PathFor(role + ".log"))) return 0;
        int n = 0;
        foreach (string line in Read(role + ".log").Split(new[] { '\r', '\n' }, StringSplitOptions.RemoveEmptyEntries))
            if (line.EndsWith("|" + trial + "|" + kind, StringComparison.Ordinal)) n++;
        return n;
    }
    internal static Rectangle Area(string which) {
        var w = Screen.PrimaryScreen.WorkingArea;
        Check(w.Width >= 830 && w.Height >= 240, "workspace too small");
        int index = which == "B" ? 0 : which == "A" ? 1 : which == "blank" ? 2 : 3;
        return new Rectangle(w.Left + 15 + index * 200, w.Top + 65, 180, 130);
    }
    internal static void SaveHandle(string which, IntPtr hwnd) {
        File.WriteAllText(PathFor(which + ".ready.tmp"), hwnd.ToInt64().ToString());
        File.Move(PathFor(which + ".ready.tmp"), PathFor(which + ".ready"));
    }

    private sealed class Surface : Form {
        private readonly string which;
        private bool pressed, dragging, over;
        private EventWaitHandle operationCancel;
        private Point start;
        protected override bool ShowWithoutActivation { get { return which == "blank"; } }
        internal Surface(string which) {
            this.which = which;
            Text = "AnyRemote native reference " + which;
            StartPosition = FormStartPosition.Manual;
            FormBorderStyle = FormBorderStyle.None; ShowInTaskbar = false; TopMost = true;
            Bounds = Area(which);
            BackColor = which == "A" ? Color.DarkGreen : which == "B" ? Color.DarkBlue : Color.Gray;
            if (which == "blank") {
                AllowDrop = true;
                DragEnter += delegate(object s, DragEventArgs e) {
                    e.Effect = DragDropEffects.None;
                    Log("refuse-enter");
                    if (Trial() != "overlap-release-reveal") return;
                    Point at = Cursor.Position;
                    Check(at == PointIn("B", 0) && GetForegroundWindow() == NativeDragRouting.Handle("A"),
                          "unexpected source or release point");
                    using (var self = Process.GetCurrentProcess()) {
                        Button(false, at, Handle, self);
                        Wait(delegate { return !Held(); }, "button released inside refusal callback");
                        PlaceRefusal(Handle, self, Area("blank"));
                    }
                    Check(Cursor.Position == at && WindowFromPoint(at) == NativeDragRouting.Handle("B"),
                          "accepting fixture not exposed at the release pixel");
                    Log("released-then-exposed");
                };
                DragOver += delegate(object s, DragEventArgs e) { e.Effect = DragDropEffects.None; };
                DragLeave += delegate { Log("refuse-leave"); };
                DragDrop += delegate(object s, DragEventArgs e) { e.Effect = DragDropEffects.None; Log("refuse-drop-callback"); };
            } else if (which == "B") {
                AllowDrop = true;
                DragEnter += delegate(object s, DragEventArgs e) {
                    bool offered = e.Data.GetDataPresent(DataFormats.UnicodeText, false);
                    if (Trial() == "hover-read-reject" || Trial() == "late-start-read") {
                        over = false;
                        bool read = offered && Token.Equals(e.Data.GetData(DataFormats.UnicodeText, false));
                        e.Effect = DragDropEffects.None;
                        Log(read ? "read-text-before-rejection" : "invalid-hover-data");
                        return;
                    }
                    over = offered && (e.AllowedEffect & DragDropEffects.Copy) != 0;
                    e.Effect = over ? DragDropEffects.Copy : DragDropEffects.None;
                    if (over && Trial() == "overlap-return" && Once("B","overlap-return","enter")) {
                        Check(Token.Equals(e.Data.GetData(DataFormats.UnicodeText,false)), "wrong data on stationary re-entry");
                        Log("read-on-stationary-reentry");
                    }
                    Log(over ? "enter" : "enter-rejected");
                };
                DragOver += delegate(object s, DragEventArgs e) { e.Effect = over ? DragDropEffects.Copy : DragDropEffects.None; };
                DragLeave += delegate { over = false; Log("leave"); };
                DragDrop += delegate(object s, DragEventArgs e) {
                    bool correct = over && Token.Equals(e.Data.GetData(DataFormats.UnicodeText, false));
                    over = false; e.Effect = correct ? DragDropEffects.Copy : DragDropEffects.None;
                    Log(correct ? "drop-text" : "drop-invalid");
                };
            }
            bool feedback = false;
            GiveFeedback += delegate { if (!feedback) { feedback = true; Log("feedback"); } };
            QueryContinueDrag += delegate(object s, QueryContinueDragEventArgs e) {
                if (File.Exists(PathFor("abort")) || (operationCancel != null && operationCancel.WaitOne(0)))
                    e.Action = DragAction.Cancel;
            };
            Shown += delegate { SaveHandle(which, Handle); };
        }
        protected override void WndProc(ref Message m) {
            bool buttonDown = m.Msg == WindowLeftDown || m.Msg == WindowDoubleClick;
            if (which == "B" || which == "sibling") {
                if (buttonDown || m.Msg == WindowLeftUp) Log(which + (buttonDown ? "-down" : "-up"));
                if (m.Msg == WindowMove && Trial().StartsWith("uncaptured",StringComparison.Ordinal)) {
                    if ((m.WParam.ToInt64() & 1) != 0) Log(which + "-motion-while-held");
                    else if (unchecked((short)m.LParam.ToInt64()) == 83) Log(which + "-after-release-motion");
                }
            }
            if (which == "A") {
                if (buttonDown) {
                    if (m.Msg == WindowDoubleClick) Log("native-double-click-down");
                    if (Trial().StartsWith("uncaptured",StringComparison.Ordinal)) {
                        Log(GetCapture() == IntPtr.Zero ? "down-without-capture" : "unexpected-capture");
                        m.Result = IntPtr.Zero; return;
                    }
                    start = PointToClient(Cursor.Position); pressed = true;
                    SetCapture(Handle);
                    Log(GetCapture() == Handle ? "down-captured" : "down-no-capture");
                    m.Result = IntPtr.Zero; return;
                }
                if (m.Msg == WindowMove && pressed && !dragging) {
                    long lp = m.LParam.ToInt64();
                    var p = new Point(unchecked((short)lp), unchecked((short)(lp >> 16)));
                    if (Trial() == "capture" && p.X < 0 && GetCapture() == Handle && (m.WParam.ToInt64() & 1) != 0)
                        Log("negative-x-while-held");
                    if (Trial() != "capture" && Math.Abs(p.X - start.X) >= 6) {
                        if (Trial().StartsWith("late-start",StringComparison.Ordinal)) {
                            Check(p.X < 0 && GetCapture() == Handle, "late OLE must begin in the captured out-of-window MOVE");
                            Log("capture-to-ole-at-" + p.X + "-" + p.Y);
                        }
                        dragging = true; pressed = false;
                        Check(GetCapture() == Handle && ReleaseCapture(), "source initial capture changed");
                        var offer = new DataObject(); offer.SetData(DataFormats.UnicodeText, false, Token);
                        Log("ole-start");
                        try {
                            string trial = Trial();
                            if (trial == "source-cancel" || trial == "stale-source-cancel") {
                                string name = @"Local\AnyRemoteDragFixture-" + Guid.NewGuid().ToString("N");
                                operationCancel = new EventWaitHandle(false, EventResetMode.ManualReset, name);
                                File.WriteAllText(PathFor(trial + ".operation.tmp"), name);
                                File.Move(PathFor(trial + ".operation.tmp"), PathFor(trial + ".operation"));
                            }
                            var result = DoDragDrop(offer, DragDropEffects.Copy);
                            Log("ole-return-" + result);
                        } finally {
                            if (operationCancel != null) { operationCancel.Dispose(); operationCancel = null; }
                            dragging = false; SourceEvents.Fence(Handle);
                        }
                    }
                }
                if (m.Msg == WindowLeftUp && pressed) {
                    bool wasCaptured = GetCapture() == Handle;
                    int signedX = unchecked((short)m.LParam.ToInt64());
                    pressed = false;
                    if (wasCaptured) ReleaseCapture();
                    Log(wasCaptured && signedX < 0 ? "up-at-negative-x" : "up-other");
                    m.Result = IntPtr.Zero; return;
                }
            }
            base.WndProc(ref m);
        }
    }

    private static int Forms() {
        using (var main = new Surface(Role))
        using (var observed = Role == "A" ? new SourceEvents(main.Handle) : null)
        using (var sibling = Role == "A" ? new Surface("sibling") : null)
        using (var timer = new System.Windows.Forms.Timer { Interval = 60 }) {
            if (sibling != null) sibling.Show();
            timer.Tick += delegate { if (File.Exists(PathFor("stop"))) main.Close(); };
            timer.Start(); Application.Run(main);
        }
        return 0;
    }
    private static Process Child(string role, string machine) {
        var pi = new ProcessStartInfo(Application.ExecutablePath,
            role + " " + machine + " \"" + DirectoryPath + "\"") { UseShellExecute = false };
        return Process.Start(pi);
    }
    private static void Wait(Func<bool> condition, string description) {
        var clock = Stopwatch.StartNew();
        while (!condition()) { Check(clock.ElapsedMilliseconds < 5000, "timeout: " + description); Thread.Sleep(12); }
    }
    private static Point PointIn(string name, int offset) {
        var a = Area(name); return new Point(a.Left + 65 + offset, a.Top + 65);
    }
    private static void Guard(Point point, IntPtr hwnd, Process owner) {
        uint pid;
        Check(!owner.HasExited && GetWindowThreadProcessId(hwnd, out pid) != 0 && pid == owner.Id
              && WindowFromPoint(point) == hwnd, "test surface not at input point");
    }
    private static bool Held() { return GetAsyncKeyState(1) < 0; }
    private static void PlaceRefusal(IntPtr hwnd, Process owner, Rectangle rect) {
        uint pid;
        Check(!owner.HasExited && GetWindowThreadProcessId(hwnd,out pid) != 0 && pid == owner.Id,
            "refusal window changed");
        Check(SetWindowPos(hwnd,new IntPtr(-1),rect.Left,rect.Top,rect.Width,rect.Height,0x0010),
            "cannot place nonactivating refusal surface");
    }
    private static IntPtr Capture(IntPtr hwnd) {
        uint pid; var gui = new Gui { Size = (uint)Marshal.SizeOf(typeof(Gui)) };
        uint thread = hwnd == IntPtr.Zero ? 0 : GetWindowThreadProcessId(hwnd, out pid);
        Check((hwnd == IntPtr.Zero || thread != 0) && GetGUIThreadInfo(thread, ref gui), "cannot read fixture GUI state");
        return gui.Capture;
    }
    private static bool Released(IntPtr source, IntPtr target, IntPtr refusal) {
        return !Held() && Capture(source) == IntPtr.Zero && Capture(target) == IntPtr.Zero
            && Capture(refusal) == IntPtr.Zero && Capture(IntPtr.Zero) == IntPtr.Zero;
    }
    private static void Move(Point p, IntPtr hwnd, Process owner) {
        Guard(p, hwnd, owner);
        int x = p.X - GetSystemMetrics(76), y = p.Y - GetSystemMetrics(77);
        int w = GetSystemMetrics(78), h = GetSystemMetrics(79);
        Check(x >= 0 && x < w && y >= 0 && y < h, "outside virtual display");
        var mouse = new MouseInput { X = (int)(((long)x * 65536 + 32768) / w),
            Y = (int)(((long)y * 65536 + 32768) / h), Flags = 0xC001 };
        Inject(mouse); Wait(delegate { return Cursor.Position == p; }, "native pointer move");
        Guard(p, hwnd, owner);
    }
    private static void Button(bool down, Point p, IntPtr hwnd, Process owner) {
        Guard(p, hwnd, owner);
        Check(Cursor.Position == p && Held() != down, "button or pointer changed");
        Inject(new MouseInput { Flags = (uint)(down ? LeftDown : LeftUp) });
    }
    private static void Inject(MouseInput mouse) {
        var input = new Input[] { new Input { Mouse = mouse } };
        Check(SendInput(1, input, Marshal.SizeOf(typeof(Input))) == 1, "input rejected");
    }
    private static IntPtr Handle(string name) {
        Wait(delegate { return File.Exists(PathFor(name + ".ready")); }, name + " ready");
        return new IntPtr(long.Parse(Read(name + ".ready")));
    }
    private static bool Once(string role, string trial, string kind) { return Count(role, trial, kind) == 1; }
    private static int Drive(string machine) {
        Check(!Directory.Exists(DirectoryPath), "fresh output directory required");
        string fresh = DirectoryPath + "." + Guid.NewGuid().ToString("N");
        Directory.CreateDirectory(fresh);
        try { Directory.Move(fresh, DirectoryPath); }
        finally { if (Directory.Exists(fresh)) Directory.Delete(fresh); }
        ownsOutput = true;
        File.WriteAllText(PathFor("trial.txt"), "starting");
        Process a = null, b = null, neutral = null; bool sentDown = false;
        EventWaitHandle firstOperation = null;
        try {
            foreach (int key in new[]{1,2,4,5,6,16,17,18}) Check(GetAsyncKeyState(key) >= 0, "input already held");
            b = Child("B", machine); IntPtr hb = Handle("B");
            neutral = Child("blank", machine); IntPtr hn = Handle("blank");
            a = Child("A", machine); IntPtr ha = Handle("A");
            IntPtr hs = Handle("sibling");
            Check(a.Id != b.Id && a.Id != neutral.Id && b.Id != neutral.Id, "independent processes required");
            var pa = PointIn("A", 0); var pb = PointIn("B", 0); var pn = PointIn("blank", 0);
            foreach (string trial in new[]{"capture","leave","return","overlap-leave","overlap-return","hover-read-reject",
                "late-start-read","late-start-refuse","uncaptured-cross","uncaptured-sibling","overlap-release-reveal",
                "source-cancel","stale-source-cancel"}) {
                File.WriteAllText(PathFor("trial.txt"), trial);
                // Use distinct DOWN pixels for the two queue-routing controls.
                if (trial == "uncaptured-cross") pa = PointIn("A", 30);
                if (trial == "uncaptured-sibling") pa = PointIn("A", 50);
                Move(pa, ha, a); Button(true, pa, ha, a); sentDown = true;
                if (trial.StartsWith("uncaptured",StringComparison.Ordinal)) {
                    Wait(delegate {return Once("A", trial, "down-without-capture") && Capture(ha) == IntPtr.Zero;}, "uncaptured DOWN");
                    bool sameThread = trial == "uncaptured-sibling";
                    string to = sameThread ? "sibling" : "B", log = sameThread ? "A" : "B";
                    IntPtr dest = sameThread ? hs : hb; Process destProcess = sameThread ? a : b;
                    Point inside = PointIn(to,0);
                    Move(inside,dest,destProcess);
                    Check(Held() && Capture(ha) == IntPtr.Zero && Capture(dest) == IntPtr.Zero, "unexpected held routing");
                    if (sameThread) Wait(delegate {return Count(log,trial,to+"-motion-while-held") > 0;}, "sibling receives held motion");
                    Button(false,inside,dest,destProcess); sentDown = false;
                    Wait(delegate {return Released(ha,hb,hn);}, "physical release");
                    Move(PointIn(to,18),dest,destProcess);
                    Wait(delegate {return Count(log,trial,to+"-after-release-motion") > 0;}, "fresh motion reaches endpoint");
                    Check(Count(log,trial,to+"-down") == 0 && Count(log,trial,to+"-up") <= 1
                        && Count("B",trial,"enter") == 0 && Count("B",trial,"drop-text") == 0, "unexpected second gesture");
                    if (sameThread) Check(Once(log,trial,to+"-up"),"sibling UP missing");
                    Log("native-endpoint-ups-" + Count(log,trial,to+"-up"));
                    Log("passed-no-held-no-capture");
                    continue;
                }
                Wait(delegate {return Once("A", trial, "down-captured") && Capture(ha) == ha;}, "source capture");
                if (trial.StartsWith("late-start",StringComparison.Ordinal)) {
                    bool shield = trial == "late-start-refuse";
                    Guard(pb,hb,b);
                    if (shield) PlaceRefusal(hn,neutral,new Rectangle(pb.X-12,pb.Y-12,24,24));
                    IntPtr dest = shield ? hn : hb; Process destProcess = shield ? neutral : b;
                    Move(pb,dest,destProcess);
                    Wait(delegate {return Once("A",trial,"ole-start") && (shield ?
                        Once("blank",trial,"refuse-enter") : Once("B",trial,"read-text-before-rejection"));},
                        "OLE handoff while handling the first MOVE outside A");
                    Check(GetForegroundWindow() == ha && Cursor.Position == pb, "handoff changed foreground or pointer");
                    Button(false,pb,dest,destProcess); sentDown = false;
                    Wait(delegate {return Once("A",trial,"event-fence") && Once("A",trial,"ole-return-None") &&
                        Released(ha,hb,hn);}, "native release after handoff");
                    Check(Count("B",trial,"enter") == 0 && Count("B",trial,"enter-rejected") == 0 &&
                        Count("B",trial,"read-text-before-rejection") == (shield ? 0 : 1) &&
                        Count("B",trial,"drop-text") == 0 && Count("B",trial,"drop-invalid") == 0, "unexpected data routing");
                    if (shield) PlaceRefusal(hn,neutral,Area("blank"));
                    Log("passed-no-held-no-capture");
                    continue;
                }
                Point end; IntPtr at; Process owner;
                if (trial == "capture") {
                    Move(pb, hb, b);
                    Wait(delegate { return Capture(ha) == ha && Count("A",trial,"negative-x-while-held") > 0; },
                        "A receives signed motion over B");
                    end = pb; at = hb; owner = b;
                } else {
                    Move(PointIn("A", 20), ha, a);
                    Wait(delegate { return Once("A", trial, "ole-start") && Capture(ha) != IntPtr.Zero; }, "native OLE loop");
                    Move(pb, hb, b);
                    if (trial == "hover-read-reject") {
                        Wait(delegate {return Once("B",trial,"read-text-before-rejection");}, "B reads offered data during hover");
                        Button(false,pb,hb,b); sentDown = false;
                        Wait(delegate {return Once("A",trial,"ole-return-None") && Once("A",trial,"event-fence") && Released(ha,hb,hn);}, "native release after rejected data");
                        Check(Count("B",trial,"drop-text") == 0 && Count("B",trial,"drop-invalid") == 0, "rejected target received Drop");
                        Log("passed-no-held-no-capture");
                        continue;
                    }
                    Wait(delegate { return Once("B", trial, "enter"); }, "B accepts native drag");
                    if (trial == "source-cancel" || trial == "stale-source-cancel") {
                        bool current = trial == "source-cancel";
                        if (current)
                            firstOperation = EventWaitHandle.OpenExisting(Read(trial + ".operation"));
                        else
                            Check(Read("source-cancel.operation") != Read(trial + ".operation"), "reused native operation");
                        firstOperation.Set();
                        Button(false,pb,hb,b); sentDown = false;
                        string expected = current ? "ole-return-None" : "ole-return-Copy";
                        Wait(delegate {return Once("A",trial,expected) && Once("A",trial,"event-fence") &&
                                              Released(ha,hb,hn);}, "operation-bound cancellation result");
                        Check(Count("B",trial,"drop-text") == (current ? 0 : 1) &&
                              Count("B",trial,"leave") == (current ? 1 : 0) && Count("B",trial,"drop-invalid") == 0,
                              "cancellation applied to the wrong drag");
                        firstOperation.Reset();
                        Log("passed-no-held-no-capture");
                        continue;
                    }
                    IntPtr receiver = Capture(ha); uint receiverPid, sourcePid;
                    uint tid = GetWindowThreadProcessId(receiver, out receiverPid);
                    uint sourceTid = GetWindowThreadProcessId(ha, out sourcePid);
                    Log(receiver == ha ? "capture-root" : tid == 0 ? "capture-none" :
                        IsChild(ha,receiver) ? "capture-source-child" :
                        tid == sourceTid && receiverPid == sourcePid ? "capture-source-thread-helper" :
                        receiverPid == sourcePid ? "capture-source-process" : "capture-external");
                    if (tid == sourceTid && receiverPid == sourcePid)
                        Log("capture-owned-by-source-" + (GetWindow(receiver,4) == ha || GetAncestor(receiver,3) == ha));
                    bool overlap = trial.StartsWith("overlap",StringComparison.Ordinal);
                    if (overlap) {
                        Guard(pb,hb,b);
                        PlaceRefusal(hn,neutral,new Rectangle(pb.X-12,pb.Y-12,24,24));
                        if (trial == "overlap-release-reveal") {
                            Wait(delegate {return Once("blank",trial,"released-then-exposed");}, "release before reveal");
                            sentDown = false;
                            Wait(delegate {return Once("A",trial,"event-fence") && Released(ha,hb,hn);},
                                 "source finished after reveal");
                            Check(Once("A",trial,"ole-return-Copy") && Once("B",trial,"drop-text") &&
                                  Count("B",trial,"enter") == 2 && Once("B",trial,"leave") &&
                                  Count("blank",trial,"refuse-drop-callback") == 0,
                                  "unexpected data outcome after release and reveal");
                            Log("passed-no-held-no-capture");
                            continue;
                        }
                        Guard(pb,hn,neutral);
                        // No mouse input between B's Enter and this observation. A native
                        // Drop may depend on a later MOVE, even after the hit window changed.
                        Wait(delegate {return Once("blank",trial,"refuse-enter");}, "stationary refusal handoff");
                        Check(Cursor.Position == pb && Held(), "pointer changed during stationary handoff");
                        Log("stationary-refusal-observed");
                        pn = pb;
                    } else {
                        pn = PointIn("blank",0); Move(pn, hn, neutral);
                    }
                    Wait(delegate { return Once("B", trial, "leave") && Once("blank",trial,"refuse-enter"); }, "native handoff to refusal surface");
                    Check(GetForegroundWindow() == ha, "neutral surface stole foreground");
                    end = pn; at = hn; owner = neutral;
                    if (trial.EndsWith("return",StringComparison.Ordinal)) {
                        if (overlap) {
                            PlaceRefusal(hn,neutral,Area("blank"));
                            Wait(delegate {return Once("B",trial,"read-on-stationary-reentry");}, "B reads on re-entry without further input");
                            Check(Cursor.Position == pb && Held(),"stationary re-entry changed pointer or button");
                        } else Move(pb, hb, b);
                        Wait(delegate { return Count("B", trial, "enter") == 2; }, "B re-entry");
                        end = pb; at = hb; owner = b;
                    }
                }
                Button(false, end, at, owner); sentDown = false;
                bool returns = trial.EndsWith("return",StringComparison.Ordinal);
                string final = trial == "capture" ? "up-at-negative-x" :
                    returns ? "ole-return-Copy" : "ole-return-None";
                Wait(delegate { return Once("A",trial,final) && (trial == "capture" || Once("A",trial,"event-fence"))
                    && Released(ha,hb,hn); }, "native release and result");
                Check(Count("B",trial,"drop-text") == (returns ? 1 : 0)
                    && Count("B",trial,"drop-invalid") == 0 && Count("B",trial,"B-down") == 0
                    && Count("B",trial,"B-up") == 0
                    && Count("B",trial,"enter") == (trial == "capture" ? 0 : returns ? 2 : 1)
                    && Count("B",trial,"leave") == (trial == "capture" ? 0 : 1), "target callbacks differ");
                Log("passed-no-held-no-capture");
                if (trial == "overlap-leave") PlaceRefusal(hn,neutral,Area("blank"));
            }
            return 0;
        } finally {
            if (firstOperation != null) firstOperation.Dispose();
            try {
                if (sentDown && Held() && neutral != null && !neutral.HasExited && File.Exists(PathFor("blank.ready"))) {
                    File.WriteAllText(PathFor("abort"),"1");
                    IntPtr hn = Handle("blank"); Rect rect;
                    Check(GetWindowRect(hn,out rect), "missing refusal surface");
                    Point safe = new Point(rect.Left+(rect.Right-rect.Left)/2,rect.Top+(rect.Bottom-rect.Top)/2);
                    Move(safe,hn,neutral); Button(false,safe,hn,neutral);
                    Log("emergency-release");
                }
            } finally {
                File.WriteAllText(PathFor("stop"),"1");
                foreach (var process in new[]{a,b,neutral}) if(process != null) using(process) {
                    Check(process.WaitForExit(6000) && process.ExitCode == 0, "fixture did not close normally");
                }
            }
        }
    }
    [STAThread]
    public static int Main(string[] args) {
        if (args.Length != 3 || !string.Equals(Environment.MachineName,args[1],StringComparison.OrdinalIgnoreCase)
            || Process.GetCurrentProcess().SessionId == 0 || !Environment.UserInteractive) return 2;
        Role = args[0]; DirectoryPath = Path.GetFullPath(args[2]);
        if (Role != "driver" && Role != "A" && Role != "B" && Role != "blank") return 2;
        try {
            Check(SetProcessDpiAwarenessContext(new IntPtr(-4)), "PMv2 unavailable");
            Application.SetUnhandledExceptionMode(UnhandledExceptionMode.ThrowException);
            return Role == "driver" ? Drive(args[1]) : Forms();
        } catch(Exception error) {
            if ((Role != "driver" || ownsOutput) && Directory.Exists(DirectoryPath))
                File.WriteAllText(PathFor(Role+".error"),error.ToString());
            return 1;
        }
    }
}
