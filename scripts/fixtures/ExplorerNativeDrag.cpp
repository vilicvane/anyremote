// Native Windows reference: Explorer supplies the real drag object and decides the effect.
// The relay receives only normal OLE callbacks. The driver operates on two fresh test views.
#define WIN32_LEAN_AND_MEAN
#include <windows.h>
#include <ole2.h>
#include <UIAutomation.h>
#include <atomic>
#include <cstdio>
#include <cwchar>
#include <exdisp.h>
#include <filesystem>
#include <fstream>
#include <initializer_list>
#include <shlguid.h>
#include <shlobj.h>
#include <shobjidl.h>
#include <string>
#include <thread>
#include <wrl/client.h>
#include <wrl/implements.h>

using Microsoft::WRL::ComPtr;
using Microsoft::WRL::ClassicCom;
using Microsoft::WRL::RuntimeClass;
using Microsoft::WRL::RuntimeClassFlags;
namespace fs = std::filesystem;
struct FolderView {
    ComPtr<IShellView> view;
    HWND root{};
    HWND viewWindow{};
};
static void report(const char *name, HRESULT hr) {
    printf("%s=0x%08lx\n", name, (unsigned long)hr);
    fflush(stdout);
}
static HRESULT openView(const fs::path &path, FolderView &result) {
    ComPtr<IShellWindows> all;
    HRESULT hr = CoCreateInstance(CLSID_ShellWindows, nullptr, CLSCTX_LOCAL_SERVER, IID_PPV_ARGS(&all));
    if (FAILED(hr))
        return hr;
    long n = 0;
    if (FAILED(hr = all->get_Count(&n)))
        return hr;
    for (long i = 0; i < n; ++i) {
        VARIANT item{};
        item.vt = VT_I4;
        item.lVal = i;
        ComPtr<IDispatch> dispatch;
        ComPtr<IWebBrowserApp> window;
        ComPtr<IServiceProvider> services;
        ComPtr<IShellBrowser> browser;
        ComPtr<IShellView> view;
        ComPtr<IFolderView> fv;
        ComPtr<IPersistFolder2> folder;
        if (FAILED(all->Item(item, &dispatch)) || !dispatch || FAILED(dispatch.As(&window)) ||
            FAILED(dispatch.As(&services)) ||
            FAILED(services->QueryService(SID_STopLevelBrowser, IID_PPV_ARGS(&browser))) ||
            FAILED(browser->QueryActiveShellView(&view)) || FAILED(view.As(&fv)) ||
            FAILED(fv->GetFolder(IID_PPV_ARGS(&folder))))
            continue;
        PIDLIST_ABSOLUTE pidl = nullptr;
        if (FAILED(folder->GetCurFolder(&pidl)))
            continue;
        wchar_t current[MAX_PATH]{};
        BOOL hasPath = SHGetPathFromIDListW(pidl, current);
        CoTaskMemFree(pidl);
        if (!hasPath || _wcsicmp(current, path.c_str()) != 0)
            continue;
        SHANDLE_PTR outer{};
        HWND child{};
        if (FAILED(window->get_HWND(&outer)) || FAILED(view->GetWindow(&child)) || !IsWindowVisible(child) ||
            GetAncestor(child, GA_ROOT) != (HWND)outer)
            continue;
        result = {view, (HWND)outer, child};
        return S_OK;
    }
    return HRESULT_FROM_WIN32(ERROR_NOT_FOUND);
}

enum class Trial { Copy, SourceView, DirectCopy, DirectLeave, MoveWithinWindow, EscapeWithinWindow,
                   Escape, Refuse, CancelRoot, CancelControl };

static bool copies(Trial trial) {
    return trial == Trial::Copy || trial == Trial::SourceView;
}

static bool withinView(Trial trial) {
    return trial == Trial::MoveWithinWindow || trial == Trial::EscapeWithinWindow;
}

static bool refuses(Trial trial) {
    return trial == Trial::Refuse || trial == Trial::CancelRoot || trial == Trial::CancelControl;
}

struct NativeRelay final : RuntimeClass<RuntimeClassFlags<ClassicCom>, IDropTarget> {
    Trial trial = Trial::Copy;
    ComPtr<IDropTarget> target;
    ComPtr<IFolderView2> sourceView, otherView;
    bool witnessedSource = false;
    std::atomic<bool> entered{false};
    std::atomic<bool> leftTarget{false};
    std::atomic<bool> dropReturned{false};
    unsigned enters = 0, leaves = 0, drops = 0;
    DWORD result = 0, enterKeys = 0, dropKeys = 0;
    POINTL incoming{}, ending{};
    bool viewState(const char *stage, HRESULT expectedSource) const {
        HRESULT source = sourceView->IsMoveInSameFolder(), other = otherView->IsMoveInSameFolder();
        printf("%s source=%08lx other=%08lx\n", stage, source, other);
        return source == expectedSource && other == S_FALSE;
    }
    HRESULT STDMETHODCALLTYPE DragEnter(IDataObject *data, DWORD keys, POINTL pt, DWORD *effect) override {
        ++enters;
        incoming = pt;
        enterKeys = keys;
        if (trial == Trial::SourceView)
            witnessedSource = viewState("dragEnter", S_OK);
        if (refuses(trial)) {
            *effect = DROPEFFECT_NONE;
            entered = true;
            return E_ABORT;
        }
        auto hr = target->DragEnter(data, keys, pt, effect);
        entered = SUCCEEDED(hr);
        report("nativeRelayEnter", hr);
        return hr;
    }
    HRESULT STDMETHODCALLTYPE DragOver(DWORD keys, POINTL pt, DWORD *effect) override {
        if (refuses(trial) || !entered) {
            *effect = DROPEFFECT_NONE;
            return S_OK;
        }
        return target->DragOver(keys, pt, effect);
    }
    HRESULT STDMETHODCALLTYPE DragLeave() override {
        ++leaves;
        if (refuses(trial) || !entered.exchange(false))
            return S_OK;
        auto hr = target->DragLeave();
        leftTarget = SUCCEEDED(hr);
        return hr;
    }
    HRESULT STDMETHODCALLTYPE Drop(IDataObject *data, DWORD keys, POINTL pt, DWORD *effect) override {
        if (refuses(trial)) {
            ++drops;
            *effect = DROPEFFECT_NONE;
            return S_OK;
        }
        if (!entered.exchange(false)) {
            *effect = DROPEFFECT_NONE;
            return S_OK;
        }
        ++drops;
        dropKeys = keys;
        ending = pt;
        auto hr = target->Drop(data, keys, pt, effect);
        result = *effect;
        report("nativeRelayDrop", hr);
        dropReturned = true;
        return hr;
    }
};
static bool mouseKey(DWORD flags) {
    INPUT input{};
    input.type = INPUT_MOUSE;
    input.mi.dwFlags = flags;
    return SendInput(1, &input, sizeof(input)) == 1;
}
static bool ctrl(bool up) {
    INPUT input{};
    input.type = INPUT_KEYBOARD;
    input.ki.wVk = VK_LCONTROL;
    input.ki.dwFlags = up ? KEYEVENTF_KEYUP : 0;
    return SendInput(1, &input, sizeof(input)) == 1;
}
static bool namedItem(HWND view, std::initializer_list<const wchar_t *> names, POINT &result) {
    ComPtr<IUIAutomation> uia;
    if (FAILED(CoCreateInstance(CLSID_CUIAutomation, nullptr, CLSCTX_INPROC_SERVER, IID_PPV_ARGS(&uia))))
        return false;
    ComPtr<IUIAutomationElement> root;
    if (FAILED(uia->ElementFromHandle(view, &root)))
        return false;
    for (auto text : names) {
        VARIANT term{};
        term.vt = VT_BSTR;
        term.bstrVal = SysAllocString(text);
        ComPtr<IUIAutomationCondition> match;
        HRESULT hr = uia->CreatePropertyCondition(UIA_NamePropertyId, term, &match);
        VariantClear(&term);
        ComPtr<IUIAutomationElement> element;
        RECT r{};
        if (SUCCEEDED(hr) && SUCCEEDED(root->FindFirst(TreeScope_Descendants, match.Get(), &element)) &&
            element && SUCCEEDED(element->get_CurrentBoundingRectangle(&r)) && r.right > r.left &&
            r.bottom > r.top) {
            result = {r.left + min(36, (r.right - r.left) / 2), (r.top + r.bottom) / 2};
            return true;
        }
    }
    return false;
}
static bool presentAt(HWND window, POINT p) {
    HWND hit = WindowFromPoint(p);
    return hit && (hit == window || IsChild(window, hit));
}

// An explicit transfer between two named live views. There is no native
// source mouse gesture to intercept, cancel or reconstruct in this trial.
static bool transferSelection(const FolderView &from, const FolderView &to, HWND cover, POINT at, Trial trial) {
    ComPtr<IFolderView> items;
    int count = 0;
    if (FAILED(from.view.As(&items)) || FAILED(items->ItemCount(SVGIO_ALLVIEW, &count)) || count != 1)
        return false;
    PITEMID_CHILD item = nullptr;
    if (FAILED(items->Item(0, &item)) || !item)
        return false;
    HRESULT selected = from.view->SelectItem(item, SVSI_SELECT | SVSI_DESELECTOTHERS);
    CoTaskMemFree(item);
    ComPtr<IDataObject> data;
    ComPtr<IDropTarget> receiver;
    if (FAILED(selected) || FAILED(from.view->GetItemObject(SVGIO_SELECTION, IID_PPV_ARGS(&data))) ||
        FAILED(to.view.As(&receiver)))
        return false;

    auto bound = [](const FolderView &view) {
        HWND live{};
        return SUCCEEDED(view.view->GetWindow(&live)) && live == view.viewWindow &&
               GetAncestor(live, GA_ROOT) == view.root;
    };
    POINT before{}, after{};
    if (!bound(from) || !bound(to) || !presentAt(cover, at) || GetAsyncKeyState(VK_LBUTTON) < 0 ||
        !GetCursorPos(&before))
        return false;
    POINTL point{at.x, at.y};
    DWORD effect = DROPEFFECT_COPY;
    HRESULT enter = receiver->DragEnter(data.Get(), MK_CONTROL | MK_LBUTTON, point, &effect);
    report("directEnter", enter);
    if (FAILED(enter))
        return false;
    bool accepted = (effect & DROPEFFECT_COPY) && bound(from) && bound(to) && presentAt(cover, at);
    effect = DROPEFFECT_COPY;
    accepted = accepted && SUCCEEDED(receiver->DragOver(MK_CONTROL | MK_LBUTTON, point, &effect)) &&
               (effect & DROPEFFECT_COPY) && bound(from) && bound(to) && presentAt(cover, at);
    if (!accepted || trial == Trial::DirectLeave) {
        HRESULT leave = receiver->DragLeave();
        report("directLeave", leave);
        accepted = accepted && SUCCEEDED(leave);
    } else {
        effect = DROPEFFECT_COPY;
        HRESULT drop = receiver->Drop(data.Get(), MK_CONTROL, point, &effect);
        report("directDrop", drop);
        accepted = SUCCEEDED(drop) && effect == DROPEFFECT_COPY;
    }
    return accepted && GetCursorPos(&after) && before.x == after.x && before.y == after.y &&
           GetAsyncKeyState(VK_LBUTTON) >= 0;
}

// Check the actual initiating queue before and after the bounded observation.
// A reply to WM_CANCELMODE and the target's E_ABORT are separate from release.
static bool refusalStillHeld(HWND root, HWND pressed, HWND sink, POINT at, Trial trial) {
    auto capture = [&]() -> HWND {
        GUITHREADINFO state{sizeof(state)};
        auto tid = GetWindowThreadProcessId(pressed, nullptr);
        if (!tid || !GetGUIThreadInfo(tid, &state) || state.hwndActive != root)
            return nullptr;
        return state.hwndCapture;
    };
    POINT cursor{};
    const HWND original = capture();
    auto sameState = [&]() {
        return GetCursorPos(&cursor) && cursor.x == at.x && cursor.y == at.y &&
               WindowFromPoint(at) == sink && GetForegroundWindow() == root &&
               IsChild(root, pressed) && capture() == original && GetAsyncKeyState(VK_LBUTTON) < 0;
    };
    if (!original || original == root || IsChild(root, original) || !sameState())
        return false;
    if (trial == Trial::CancelRoot || trial == Trial::CancelControl) {
        DWORD_PTR response = 0;
        HWND recipient = trial == Trial::CancelRoot ? root : pressed;
        if (!SendMessageTimeoutW(recipient, WM_CANCELMODE, 0, 0,
                                 SMTO_BLOCK | SMTO_ABORTIFHUNG, 300, &response))
            return false;
        printf("cancelMessageReply=%llu\n", static_cast<unsigned long long>(response));
    }
    Sleep(500);
    const bool held = sameState();
    printf("refusedWhileCapturedAndHeld=%d\n", int(held));
    return held;
}

// Explicit test-user Escape during an accepted OLE hover. Leave must reach
// the real target and capture must end while the initiating button is down.
static bool escapeWhileHeld(HWND root, HWND pressed, HWND sink, POINT at, NativeRelay *target) {
    GUITHREADINFO state{sizeof(state)}, foreground{sizeof(foreground)};
    DWORD tid = GetWindowThreadProcessId(pressed, nullptr);
    POINT cursor{};
    if (!tid || !GetGUIThreadInfo(tid, &state) || !GetGUIThreadInfo(0, &foreground) ||
        state.hwndActive != root || GetForegroundWindow() != root || !state.hwndCapture ||
        state.hwndCapture != foreground.hwndCapture || (target && !target->entered) || !presentAt(sink, at) ||
        !GetCursorPos(&cursor) || cursor.x != at.x || cursor.y != at.y ||
        GetAsyncKeyState(VK_LBUTTON) >= 0 || GetAsyncKeyState(VK_ESCAPE) < 0)
        return false;
    INPUT keys[2]{};
    keys[0].type = keys[1].type = INPUT_KEYBOARD;
    keys[0].ki.wVk = keys[1].ki.wVk = VK_ESCAPE;
    keys[1].ki.dwFlags = KEYEVENTF_KEYUP;
    UINT sent = SendInput(2, keys, sizeof(INPUT));
    if (sent == 1)
        SendInput(1, &keys[1], sizeof(INPUT));
    if (sent != 2)
        return false;
    for (int i = 0; i < 100; ++i) {
        if (GetGUIThreadInfo(tid, &state) && !state.hwndCapture && (!target || target->leftTarget) &&
            GetAsyncKeyState(VK_ESCAPE) >= 0 && GetAsyncKeyState(VK_LBUTTON) < 0) {
            puts("escapeReleasedCaptureBeforeButtonUp=1");
            return true;
        }
        Sleep(10);
    }
    return false;
}
static bool dragWhileHeld(HWND source, HWND pressed, HWND target, POINT start, POINT end,
                          Trial trial, NativeRelay *spy, bool &modified) {
    Sleep(80);
    POINT step{start.x + 14, start.y};
    if (withinView(trial)) {
        LONG dx = end.x - start.x, dy = end.y - start.y;
        LONG extent = max(labs(dx), labs(dy));
        step = extent > 14 ? POINT{start.x + MulDiv(dx, 14, extent), start.y + MulDiv(dy, 14, extent)} : end;
    }
    if (!presentAt(source, step) || !SetCursorPos(step.x, step.y))
        return false;
    Sleep(200);
    HWND root = GetAncestor(source, GA_ROOT);
    if (withinView(trial)) {
        if (GetForegroundWindow() != root || !presentAt(source, end) || !SetCursorPos(end.x, end.y))
            return false;
        Sleep(100);
        POINT cursor{};
        GUITHREADINFO state{sizeof(state)};
        DWORD tid = GetWindowThreadProcessId(pressed, nullptr);
        bool held = tid && GetGUIThreadInfo(tid, &state) && state.hwndCapture && state.hwndActive == root &&
                    GetCursorPos(&cursor) && cursor.x == end.x && cursor.y == end.y &&
                    GetAsyncKeyState(VK_LBUTTON) < 0 && presentAt(source, end);
        printf("withinViewOffset=%ld,%ld\nheldAtFolder=%d\n", end.x - start.x, end.y - start.y, int(held));
        return held && (trial != Trial::EscapeWithinWindow || escapeWhileHeld(root, pressed, source, end, nullptr));
    }
    if (!spy)
        return false;
    if (refuses(trial)) {
        // Move the refusal surface over the last source pixel; the mouse is stationary.
        end = step;
        if (!SetWindowPos(target, HWND_TOPMOST, step.x - 16, step.y - 16, 32, 32, SWP_NOACTIVATE))
            return false;
    } else {
        if (copies(trial) && !(modified = ctrl(false)))
            return false;
        if (!presentAt(target, end) || !SetCursorPos(end.x, end.y))
            return false;
    }
    for (int i = 0; i < 80 && !spy->entered; ++i)
        Sleep(40);
    if (!spy->entered || !presentAt(target, end))
        return false;
    if (trial == Trial::Escape)
        return escapeWhileHeld(root, pressed, target, end, spy);
    if (refuses(trial))
        return refusalStillHeld(root, pressed, target, end, trial);
    return true;
}

static bool performGesture(HWND source, HWND target, POINT start, POINT end, Trial trial, NativeRelay *spy) {
    if (!presentAt(source, start) || !presentAt(target, end))
        return false;
    for (int key : {VK_LBUTTON, VK_RBUTTON, VK_MBUTTON, VK_XBUTTON1, VK_XBUTTON2, VK_SHIFT, VK_CONTROL,
                    VK_MENU, VK_ESCAPE}) {
        if (GetAsyncKeyState(key) < 0)
            return false;
    }
    POINT original{};
    if (!GetCursorPos(&original) || !SetCursorPos(start.x, start.y))
        return false;
    HWND pressed = WindowFromPoint(start);
    if (!presentAt(source, start) || !mouseKey(MOUSEEVENTF_LEFTDOWN))
        return false;

    bool modified = false;
    bool ok = dragWhileHeld(source, pressed, target, start, end, trial, spy, modified);
    ok = mouseKey(MOUSEEVENTF_LEFTUP) && ok;
    // Changing Ctrl before the target processes UP can turn a copy into a move.
    if (ok && copies(trial) && spy) {
        for (int i = 0; i < 80 && !spy->dropReturned; i++)
            Sleep(40);
    }
    if (modified)
        ctrl(true);
    bool released = false;
    for (int i = 0; i < 50; ++i) {
        GUITHREADINFO state{sizeof(state)};
        DWORD tid = GetWindowThreadProcessId(pressed, nullptr);
        if (tid && GetGUIThreadInfo(tid, &state) && !state.hwndCapture &&
            GetAsyncKeyState(VK_LBUTTON) >= 0 && GetAsyncKeyState(VK_CONTROL) >= 0) {
            released = true;
            break;
        }
        Sleep(20);
    }
    if (released)
        SetCursorPos(original.x, original.y);
    printf("initiatingRelease=%d\n", int(released));
    return ok && released;
}
static int relayTrial(const fs::path &base, Trial trial) {
    FolderView a, b;
    for (int i = 0; i < 60; i++) {
        if (SUCCEEDED(openView(base / L"source", a)) && SUCCEEDED(openView(base / L"target", b)))
            break;
        Sleep(100);
    }
    if (!a.view || !b.view || a.root == b.root)
        return 11;
    // The lab runner authorizes only the new top-level windows for these two folders.
    unsigned long long ownedA = 0, ownedB = 0;
    std::ifstream ids(base / L"roots.txt");
    ids >> ownedA >> ownedB;
    if (!ids || ownedA != (UINT_PTR)a.root || ownedB != (UINT_PTR)b.root)
        return 12;
    RECT area{};
    SystemParametersInfoW(SPI_GETWORKAREA, 0, &area, 0);
    int half = (area.right - area.left) / 2, height = area.bottom - area.top;
    if (half < 420 || height < 420)
        return 13;
    ShowWindow(b.root, SW_RESTORE);
    ShowWindow(a.root, SW_RESTORE);
    if (!SetWindowPos(b.root, HWND_TOP, area.left + half, area.top, half, height, SWP_NOACTIVATE) ||
        !SetWindowPos(a.root, HWND_TOP, area.left, area.top, half, height, SWP_NOACTIVATE))
        return 14;
    SetForegroundWindow(a.root);
    Sleep(300);
    const auto itemNames = {L"AnyRemoteDragItem", L"AnyRemoteDragItem.txt"};
    if (withinView(trial)) {
        POINT start{}, folder{};
        if (!namedItem(a.viewWindow, itemNames, start) ||
            !namedItem(a.viewWindow, {L"AnyRemoteDropHere"}, folder))
            return 21;
        return performGesture(a.viewWindow, a.viewWindow, start, folder, trial, nullptr) ? 0 : 22;
    }
    auto handler = Microsoft::WRL::Make<NativeRelay>();
    handler->trial = trial;
    if (trial == Trial::SourceView &&
        (FAILED(a.view.As(&handler->sourceView)) || FAILED(b.view.As(&handler->otherView)) ||
         !handler->viewState("beforeDown", S_FALSE)))
        return 24;
    if (!refuses(trial) && FAILED(b.view.As(&handler->target)))
        return 15;
    RECT r{};
    if (!GetWindowRect(b.viewWindow, &r))
        return 16;
    POINT end{(r.left + r.right) / 2, (r.top + r.bottom) / 2};
    WNDCLASSW surface{};
    surface.lpfnWndProc = DefWindowProcW;
    surface.hInstance = GetModuleHandleW(nullptr);
    surface.lpszClassName = L"AnyRemoteExplorerFixtureSurface";
    if (!RegisterClassW(&surface))
        return 17;
    HWND sink = CreateWindowExW(WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE, surface.lpszClassName,
                                L"AnyRemote OLE fixture", WS_POPUP | WS_VISIBLE, end.x - 32, end.y - 32, 64,
                                64, nullptr, nullptr, GetModuleHandleW(nullptr), nullptr);
    if (!sink)
        return 17;
    HRESULT hr = RegisterDragDrop(sink, handler.Get());
    report("relayRegistered", hr);
    if (FAILED(hr)) {
        DestroyWindow(sink);
        return 18;
    }
    if (trial == Trial::DirectCopy || trial == Trial::DirectLeave) {
        bool ok = transferSelection(a, b, sink, end, trial);
        RevokeDragDrop(sink);
        DestroyWindow(sink);
        printf("coverEnters=%u\ncoverDrops=%u\n", handler->enters, handler->drops);
        return ok && !handler->enters && !handler->drops ? 0 : 26;
    }
    POINT start{};
    bool found = false;
    for (int i = 0; i < 15 && !found; i++) {
        found = namedItem(a.viewWindow, itemNames, start);
        if (!found)
            Sleep(150);
    }
    printf("realSourceItem=%d\n", int(found));
    bool gesture = false;
    if (found) {
        std::atomic<bool> complete{false};
        std::thread driver([&] {
            gesture = performGesture(a.viewWindow, sink, start, end, trial, handler.Get());
            complete = true;
            PostMessageW(sink, WM_NULL, 0, 0);
        });
        while (!complete) {
            MSG m;
            if (GetMessageW(&m, nullptr, 0, 0) <= 0)
                break;
            TranslateMessage(&m);
            DispatchMessageW(&m);
        }
        driver.join();
    }
    RevokeDragDrop(sink);
    DestroyWindow(sink);
    bool preservedPoints = handler->incoming.x == end.x && handler->incoming.y == end.y &&
                           handler->ending.x == end.x && handler->ending.y == end.y;
    printf("enters=%u\nleaves=%u\ndrops=%u\nnativeEffect=%lu\n"
           "enterKeys=%lu\ndropKeys=%lu\nunmodifiedCoordinates=%d\n",
           handler->enters, handler->leaves, handler->drops, handler->result, handler->enterKeys,
           handler->dropKeys, int(preservedPoints));
    constexpr DWORD testedKeys = MK_CONTROL | MK_LBUTTON;
    bool copied = handler->enters == 1 && handler->leaves == 0 &&
                  handler->drops == 1 && handler->result == DROPEFFECT_COPY;
    bool preservedKeys = (handler->enterKeys & testedKeys) == testedKeys &&
                         (handler->dropKeys & testedKeys) == MK_CONTROL;
    if (trial == Trial::SourceView && (!handler->witnessedSource || !handler->viewState("afterUp", S_FALSE)))
        return 25;
    if (trial == Trial::Escape)
        return gesture && handler->enters == 1 && handler->leaves == 1 && handler->drops == 0 ? 0 : 23;
    if (refuses(trial))
        return gesture && handler->enters == 1 && handler->drops == 0 &&
               (handler->enterKeys & testedKeys) == MK_LBUTTON ? 0 : 20;
    return gesture && preservedPoints && copied && preservedKeys ? 0 : 19;
}

int wmain(int argc, wchar_t **argv) {
    if (argc != 3 && argc != 4)
        return 2;
    Trial trial = Trial::Copy;
    if (argc == 4) {
        if (!_wcsicmp(argv[3], L"Refuse")) trial = Trial::Refuse;
        else if (!_wcsicmp(argv[3], L"SourceView")) trial = Trial::SourceView;
        else if (!_wcsicmp(argv[3], L"DirectCopy")) trial = Trial::DirectCopy;
        else if (!_wcsicmp(argv[3], L"DirectLeave")) trial = Trial::DirectLeave;
        else if (!_wcsicmp(argv[3], L"MoveWithinWindow")) trial = Trial::MoveWithinWindow;
        else if (!_wcsicmp(argv[3], L"EscapeWithinWindow")) trial = Trial::EscapeWithinWindow;
        else if (!_wcsicmp(argv[3], L"Escape")) trial = Trial::Escape;
        else if (!_wcsicmp(argv[3], L"CancelRoot")) trial = Trial::CancelRoot;
        else if (!_wcsicmp(argv[3], L"CancelControl")) trial = Trial::CancelControl;
        else return 2;
    }
    wchar_t name[MAX_COMPUTERNAME_LENGTH + 1]{};
    DWORD length = _countof(name), session = 0;
    if (!GetComputerNameW(name, &length) || _wcsicmp(name, argv[1]) ||
        !ProcessIdToSessionId(GetCurrentProcessId(), &session) || session == 0)
        return 2;
    fs::path base(argv[2]);
    if (!base.is_absolute() || !fs::is_regular_file(base / L"roots.txt") ||
        base.filename().wstring().rfind(L"AnyRemoteExplorerDrag-", 0) != 0)
        return 2;
    if (!SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) &&
        !AreDpiAwarenessContextsEqual(GetThreadDpiAwarenessContext(),
                                      DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2))
        return 2;
    HRESULT hr = OleInitialize(nullptr);
    if (FAILED(hr))
        return 2;
    int code = relayTrial(base, trial);
    OleUninitialize();
    return code;
}
