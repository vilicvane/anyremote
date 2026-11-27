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

struct NativeRelay final : RuntimeClass<RuntimeClassFlags<ClassicCom>, IDropTarget> {
    ComPtr<IDropTarget> target;
    std::atomic<bool> entered{false};
    std::atomic<bool> dropReturned{false};
    unsigned enters = 0, leaves = 0, drops = 0;
    DWORD result = 0, enterKeys = 0, dropKeys = 0;
    POINTL incoming{}, ending{};
    HRESULT STDMETHODCALLTYPE DragEnter(IDataObject *data, DWORD keys, POINTL pt, DWORD *effect) override {
        ++enters;
        incoming = pt;
        enterKeys = keys;
        auto hr = target->DragEnter(data, keys, pt, effect);
        entered = SUCCEEDED(hr);
        report("nativeRelayEnter", hr);
        return hr;
    }
    HRESULT STDMETHODCALLTYPE DragOver(DWORD keys, POINTL pt, DWORD *effect) override {
        if (!entered) {
            *effect = DROPEFFECT_NONE;
            return S_OK;
        }
        return target->DragOver(keys, pt, effect);
    }
    HRESULT STDMETHODCALLTYPE DragLeave() override {
        ++leaves;
        if (!entered.exchange(false))
            return S_OK;
        return target->DragLeave();
    }
    HRESULT STDMETHODCALLTYPE Drop(IDataObject *data, DWORD keys, POINTL pt, DWORD *effect) override {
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
static bool namedItem(HWND view, POINT &result) {
    ComPtr<IUIAutomation> uia;
    if (FAILED(CoCreateInstance(CLSID_CUIAutomation, nullptr, CLSCTX_INPROC_SERVER, IID_PPV_ARGS(&uia))))
        return false;
    ComPtr<IUIAutomationElement> root;
    if (FAILED(uia->ElementFromHandle(view, &root)))
        return false;
    for (auto text : {L"AnyRemoteDragItem", L"AnyRemoteDragItem.txt"}) {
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
static bool performGesture(HWND source, HWND relay, POINT start, POINT end, NativeRelay &spy) {
    if (!presentAt(source, start) || !presentAt(relay, end))
        return false;
    for (int key :
         {VK_LBUTTON, VK_RBUTTON, VK_MBUTTON, VK_XBUTTON1, VK_XBUTTON2, VK_SHIFT, VK_CONTROL, VK_MENU}) {
        if (GetAsyncKeyState(key) < 0)
            return false;
    }
    POINT original{};
    GetCursorPos(&original);
    bool modified = false, held = false, ok = false;
    if (SetCursorPos(start.x, start.y) && presentAt(source, start) &&
        (held = mouseKey(MOUSEEVENTF_LEFTDOWN))) {
        Sleep(80);
        POINT step{start.x + 14, start.y};
        if (presentAt(source, step) && SetCursorPos(step.x, step.y)) {
            Sleep(200);
            modified = ctrl(false);
            if (modified && presentAt(relay, end) && SetCursorPos(end.x, end.y)) {
                for (int i = 0; i < 80 && !spy.entered; i++)
                    Sleep(40);
                ok = spy.entered && presentAt(relay, end);
            }
        }
    }
    if (held)
        ok = mouseKey(MOUSEEVENTF_LEFTUP) && ok;
    // Changing Ctrl before the target processes UP can turn a copy into a move.
    if (ok) {
        for (int i = 0; i < 80 && !spy.dropReturned; i++)
            Sleep(40);
    }
    if (modified)
        ctrl(true);
    for (int i = 0; i < 50 && (GetAsyncKeyState(VK_LBUTTON) < 0 || GetAsyncKeyState(VK_CONTROL) < 0); ++i)
        Sleep(20);
    bool released = GetAsyncKeyState(VK_LBUTTON) >= 0 && GetAsyncKeyState(VK_CONTROL) >= 0;
    Sleep(100);
    SetCursorPos(original.x, original.y);
    printf("initiatingRelease=%d\n", int(released));
    return ok && released;
}
static int relayTrial(const fs::path &base) {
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
    auto handler = Microsoft::WRL::Make<NativeRelay>();
    if (FAILED(b.view.As(&handler->target)))
        return 15;
    RECT r{};
    if (!GetWindowRect(b.viewWindow, &r))
        return 16;
    POINT end{(r.left + r.right) / 2, (r.top + r.bottom) / 2};
    HWND sink = CreateWindowExW(WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE, L"STATIC",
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
    POINT start{};
    bool found = false;
    for (int i = 0; i < 15 && !found; i++) {
        found = namedItem(a.viewWindow, start);
        if (!found)
            Sleep(150);
    }
    printf("realSourceItem=%d\n", int(found));
    bool gesture = false;
    if (found) {
        std::atomic<bool> complete{false};
        std::thread driver([&] {
            gesture = performGesture(a.viewWindow, sink, start, end, *handler.Get());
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
    return gesture && preservedPoints && copied && preservedKeys ? 0 : 19;
}

int wmain(int argc, wchar_t **argv) {
    if (argc != 3)
        return 2;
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
    int code = relayTrial(base);
    OleUninitialize();
    return code;
}
