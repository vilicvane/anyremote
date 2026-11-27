// A two-process Rich Edit control experiment on a private, never switched desktop.
#include <windows.h>
#include <ole2.h>
#include <oleacc.h>
#include <richedit.h>
#include <richole.h>
#include <textserv.h>
#include <wrl/client.h>
#include <wrl/implements.h>
#include <cstdio>
#include <cstring>
#include <stdexcept>
#include <string>
#include <utility>

using Microsoft::WRL::ComPtr;
// richole.h defines this IID but does not annotate its legacy interface for WRL.
struct __declspec(uuid("00020D03-0000-0000-C000-000000000046")) IRichEditOleCallback;
constexpr wchar_t windowClass[] = L"AnyRemoteOwnedDropFixture";
constexpr wchar_t sample[] = L"AnyRemote \u6587\u672c";
enum : UINT { GetTarget = WM_APP + 1, GetSibling, GetStockEdit, AddCover, ReplaceTarget,
    GrantTarget, RevokeTarget, VerifyText, ReadCounts };

void require(bool ok, const char* operation) {
    if (!ok) throw std::runtime_error(operation);
}

void checked(HRESULT hr, const char* operation) {
    if (FAILED(hr)) {
        std::fprintf(stderr, "%s: 0x%08lx\n", operation, hr);
        throw std::runtime_error(operation);
    }
}

ComPtr<IRichEditOle> ownedEdit(HWND edit) {
    DWORD pid = 0;
    require(GetWindowThreadProcessId(edit, &pid) == GetCurrentThreadId()
        && pid == GetCurrentProcessId(), "not this fixture's own UI thread");
    ComPtr<IRichEditOle> ole;
    require(SendMessageW(edit, EM_GETOLEINTERFACE, 0, reinterpret_cast<LPARAM>(ole.GetAddressOf()))
        && ole, "EM_GETOLEINTERFACE");
    return ole;
}

// The participating application keeps the native interface inside its own STA.
// A retained COM proxy is bound to one control lifetime, including across re-creation.
class Endpoint final : public IDropTarget {
    LONG references = 1;
    ComPtr<IDropTarget> native;
    bool entered = false;
    HRESULT unavailable(DWORD* effect) const {
        *effect = DROPEFFECT_NONE;
        return native ? E_UNEXPECTED : CO_E_OBJNOTCONNECTED;
    }
public:
    explicit Endpoint(HWND edit) {
        auto iid = reinterpret_cast<const IID*>(GetProcAddress(GetModuleHandleW(L"msftedit.dll"), "IID_ITextServices"));
        require(iid != nullptr, "IID_ITextServices");
        ComPtr<ITextServices> services;
        checked(ownedEdit(edit)->QueryInterface(*iid, reinterpret_cast<void**>(services.GetAddressOf())), "ITextServices");
        checked(services->TxGetDropTarget(&native), "TxGetDropTarget");
    }
    void revoke() {
        auto old = std::move(native);
        bool leave = entered;
        entered = false;
        if (leave && old) old->DragLeave();
    }
    HRESULT STDMETHODCALLTYPE QueryInterface(REFIID iid, void** out) override {
        if (!out) return E_POINTER;
        *out = nullptr;
        if (iid != IID_IUnknown && iid != IID_IDropTarget) return E_NOINTERFACE;
        *out = static_cast<IDropTarget*>(this);
        AddRef();
        return S_OK;
    }
    ULONG STDMETHODCALLTYPE AddRef() override { return InterlockedIncrement(&references); }
    ULONG STDMETHODCALLTYPE Release() override {
        auto remaining = InterlockedDecrement(&references);
        if (!remaining) delete this;
        return remaining;
    }
    HRESULT STDMETHODCALLTYPE DragEnter(IDataObject* data, DWORD keys, POINTL pt, DWORD* effect) override {
        auto dest = native;
        if (!dest || entered) return unavailable(effect);
        entered = true;
        auto hr = dest->DragEnter(data, keys, pt, effect);
        if (FAILED(hr)) entered = false;
        return hr;
    }
    HRESULT STDMETHODCALLTYPE DragOver(DWORD keys, POINTL pt, DWORD* effect) override {
        auto dest = native;
        if (!dest || !entered) return unavailable(effect);
        return dest->DragOver(keys, pt, effect);
    }
    HRESULT STDMETHODCALLTYPE DragLeave() override {
        auto dest = native;
        if (!dest || !entered) return E_UNEXPECTED;
        entered = false;
        return dest->DragLeave();
    }
    HRESULT STDMETHODCALLTYPE Drop(IDataObject* data, DWORD keys, POINTL pt, DWORD* effect) override {
        auto dest = native;
        if (!dest || !entered) return unavailable(effect);
        entered = false;
        return dest->Drop(data, keys, pt, effect);
    }
};

// Each actual control observes the data it is offered, even if its text never changes.
class ReadObserver final : public Microsoft::WRL::RuntimeClass<
    Microsoft::WRL::RuntimeClassFlags<Microsoft::WRL::ClassicCom>, IRichEditOleCallback> {
public:
    unsigned offers = 0, reads = 0;
    HRESULT STDMETHODCALLTYPE QueryAcceptData(IDataObject* data, CLIPFORMAT*, DWORD operation, BOOL, HGLOBAL) override {
        if (operation != RECO_DROP) return S_OK;
        ++offers;
        if (!data) return E_POINTER;
        FORMATETC format{CF_UNICODETEXT, nullptr, DVASPECT_CONTENT, -1, TYMED_HGLOBAL};
        STGMEDIUM medium{};
        auto hr = data->GetData(&format, &medium);
        if (FAILED(hr)) return hr;
        bool matches = false;
        if (medium.tymed == TYMED_HGLOBAL && GlobalSize(medium.hGlobal) >= sizeof(sample)) {
            if (auto bytes = GlobalLock(medium.hGlobal)) {
                matches = std::memcmp(bytes, sample, sizeof(sample)) == 0;
                GlobalUnlock(medium.hGlobal);
            }
        }
        ReleaseStgMedium(&medium);
        if (!matches) return DV_E_FORMATETC;
        ++reads;
        return S_OK; // Rich Edit still performs its own acceptance and insertion.
    }
    HRESULT STDMETHODCALLTYPE GetNewStorage(IStorage**) override { return E_NOTIMPL; }
    HRESULT STDMETHODCALLTYPE GetInPlaceContext(IOleInPlaceFrame**, IOleInPlaceUIWindow**, OLEINPLACEFRAMEINFO*) override { return E_NOTIMPL; }
    HRESULT STDMETHODCALLTYPE ShowContainerUI(BOOL) override { return S_OK; }
    HRESULT STDMETHODCALLTYPE QueryInsertObject(CLSID*, IStorage*, LONG) override { return E_NOTIMPL; }
    HRESULT STDMETHODCALLTYPE DeleteObject(IOleObject*) override { return S_OK; }
    HRESULT STDMETHODCALLTYPE ContextSensitiveHelp(BOOL) override { return E_NOTIMPL; }
    HRESULT STDMETHODCALLTYPE GetClipboardData(CHARRANGE*, DWORD, IDataObject**) override { return E_NOTIMPL; }
    HRESULT STDMETHODCALLTYPE GetDragDropEffect(BOOL, DWORD, DWORD*) override { return E_NOTIMPL; }
    HRESULT STDMETHODCALLTYPE GetContextMenu(WORD, IOleObject*, CHARRANGE*, HMENU*) override { return E_NOTIMPL; }
};

struct View {
    HWND window = nullptr;
    HWND edit = nullptr;
    ComPtr<Endpoint> endpoint;
    ComPtr<ReadObserver> observer;
};
struct Server {
    HWND manager = nullptr, stockEdit = nullptr;
    View target, sibling, cover;
};

LRESULT CALLBACK viewProc(HWND window, UINT msg, WPARAM wp, LPARAM lp) {
    if (msg == WM_NCCREATE) {
        auto cs = reinterpret_cast<CREATESTRUCTW*>(lp);
        SetWindowLongPtrW(window, GWLP_USERDATA, reinterpret_cast<LONG_PTR>(cs->lpCreateParams));
    }
    auto view = reinterpret_cast<View*>(GetWindowLongPtrW(window, GWLP_USERDATA));
    if (view && msg == WM_GETOBJECT && static_cast<LONG>(lp) == OBJID_NATIVEOM && view->endpoint)
        return LresultFromObject(IID_IDropTarget, wp, view->endpoint.Get());
    if (view && msg == WM_DESTROY && view->endpoint) {
        view->endpoint->revoke();
        view->endpoint.Reset();
    }
    return DefWindowProcW(window, msg, wp, lp);
}

HWND makeEdit(HWND parent, const wchar_t* value) {
    DWORD style = ES_MULTILINE | (parent ? WS_CHILD | WS_VISIBLE : WS_POPUP);
    auto edit = CreateWindowExW(0, MSFTEDIT_CLASS, value, style, 0, 0, 250, 90,
        parent, nullptr, GetModuleHandleW(nullptr), nullptr);
    require(edit != nullptr, "create Rich Edit");
    return edit;
}

void openView(View& view, const wchar_t* title, int x) {
    view.window = CreateWindowExW(WS_EX_NOACTIVATE, windowClass, title, WS_POPUP,
        x, 20, 250, 90, nullptr, nullptr, GetModuleHandleW(nullptr), &view);
    require(view.window != nullptr, "create existing view");
    view.edit = makeEdit(view.window, L"");
    view.observer = Microsoft::WRL::Make<ReadObserver>();
    require(view.observer && SendMessageW(view.edit, EM_SETOLECALLBACK, 0,
        reinterpret_cast<LPARAM>(static_cast<IRichEditOleCallback*>(view.observer.Get()))), "install Rich Edit observer");
    require(SetWindowPos(view.window, HWND_TOP, 0, 0, 0, 0,
        SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW) != FALSE, "show view on private desktop");
}

std::wstring valueOf(const View& view) {
    if (!view.edit) return L"";
    require(IsWindow(view.edit) != FALSE, "control destroyed before comparison");
    wchar_t text[128]{};
    GetWindowTextW(view.edit, text, ARRAYSIZE(text));
    return text;
}

LRESULT CALLBACK managerProc(HWND window, UINT msg, WPARAM wp, LPARAM lp) {
    if (msg == WM_NCCREATE) {
        auto cs = reinterpret_cast<CREATESTRUCTW*>(lp);
        SetWindowLongPtrW(window, GWLP_USERDATA, reinterpret_cast<LONG_PTR>(cs->lpCreateParams));
    }
    auto server = reinterpret_cast<Server*>(GetWindowLongPtrW(window, GWLP_USERDATA));
    try {
        if (server) switch (msg) {
        case GetTarget: return reinterpret_cast<LRESULT>(server->target.window);
        case GetSibling: return reinterpret_cast<LRESULT>(server->sibling.window);
        case GetStockEdit: return reinterpret_cast<LRESULT>(server->stockEdit);
        case GrantTarget:
            if (server->target.endpoint) return 0;
            server->target.endpoint.Attach(new Endpoint(server->target.edit));
            return 1;
        case RevokeTarget:
            if (!server->target.endpoint) return 0;
            server->target.endpoint->revoke();
            server->target.endpoint.Reset();
            return 1;
        case AddCover:
            if (!server->cover.window) openView(server->cover, L"late sibling", 20);
            return reinterpret_cast<LRESULT>(server->cover.window);
        case ReplaceTarget:
            if (!DestroyWindow(server->target.window)) return 0;
            openView(server->target, L"target", 20);
            return reinterpret_cast<LRESULT>(server->target.window);
        case VerifyText:
            // Pin the original unapproved sibling and the new window to empty in every case.
            return valueOf(server->target) == (wp ? sample : L"") && valueOf(server->sibling).empty()
                && valueOf(server->cover).empty() && server->sibling.observer->offers == 0
                && (!server->cover.observer || server->cover.observer->offers == 0)
                && server->target.observer->offers == server->target.observer->reads;
        case ReadCounts: return server->target.observer->reads;
        case WM_CLOSE: DestroyWindow(window); return 0;
        case WM_DESTROY: PostQuitMessage(0); return 0;
        }
    } catch (const std::exception& e) { std::fprintf(stderr, "server: %s\n", e.what()); return 0; }
    return DefWindowProcW(window, msg, wp, lp);
}

int serve(const wchar_t* ticket) {
    auto ready = OpenEventW(EVENT_MODIFY_STATE, FALSE, ticket);
    require(ready != nullptr, "open parent ready event");
    WNDCLASSW wc{};
    wc.hInstance = GetModuleHandleW(nullptr);
    wc.lpfnWndProc = viewProc;
    wc.lpszClassName = windowClass;
    require(RegisterClassW(&wc) != 0, "register view class");
    wc.lpfnWndProc = managerProc;
    wc.lpszClassName = L"AnyRemoteDropFixtureManager";
    require(RegisterClassW(&wc) != 0, "register manager class");
    Server server;
    server.manager = CreateWindowExW(0, wc.lpszClassName, ticket, WS_POPUP, 0, 0, 10, 10,
        nullptr, nullptr, wc.hInstance, &server);
    require(server.manager != nullptr, "create manager");
    openView(server.target, L"target", 20);
    openView(server.sibling, L"existing sibling", 320);
    server.stockEdit = makeEdit(nullptr, L""); // No observer, custom window procedure or exported endpoint.
    require(SetEvent(ready) != FALSE, "notify parent");
    CloseHandle(ready);
    MSG message;
    int status;
    while ((status = GetMessageW(&message, nullptr, 0, 0)) > 0) {
        TranslateMessage(&message);
        DispatchMessageW(&message);
    }
    if (server.cover.window) DestroyWindow(server.cover.window);
    DestroyWindow(server.sibling.window);
    DestroyWindow(server.target.window);
    DestroyWindow(server.stockEdit);
    return status < 0 ? 1 : 0;
}

DWORD_PTR command(HWND manager, UINT msg, WPARAM arg = 0) {
    DWORD_PTR result = 0;
    require(SendMessageTimeoutW(manager, msg, arg, 0, SMTO_ABORTIFHUNG, 5000, &result) && result, "fixture command");
    return result;
}

ComPtr<IDropTarget> query(HWND view, bool expected) {
    ComPtr<IDropTarget> endpoint;
    auto hr = AccessibleObjectFromWindow(view, static_cast<DWORD>(OBJID_NATIVEOM), IID_PPV_ARGS(&endpoint));
    if (expected) checked(hr, "get existing window's explicit endpoint");
    else {
        require(FAILED(hr) && !endpoint, "ungranted window exposed endpoint");
        std::printf("unexposed window query: 0x%08lx\n", hr);
    }
    return endpoint;
}

void exercise(HWND manager) {
    auto target = reinterpret_cast<HWND>(command(manager, GetTarget));
    auto sibling = reinterpret_cast<HWND>(command(manager, GetSibling));
    query(target, false);
    query(sibling, false);
    auto stock = reinterpret_cast<HWND>(command(manager, GetStockEdit));
    query(stock, false);
    command(manager, GrantTarget);
    auto receiver = query(target, true);

    auto source = makeEdit(nullptr, sample);
    CHARRANGE range{0, static_cast<LONG>(wcslen(sample))};
    ComPtr<IDataObject> data;
    checked(ownedEdit(source)->GetClipboardData(&range, 0, &data), "source range data object");
    RECT rect{};
    require(GetWindowRect(target, &rect) != FALSE, "target rect");
    POINTL pt{rect.left + 12, rect.top + 12};
    DWORD effect = DROPEFFECT_COPY;
    checked(receiver->DragEnter(data.Get(), MK_LBUTTON | MK_CONTROL, pt, &effect), "enter target");
    require(effect == DROPEFFECT_COPY, "target did not accept copy");
    auto hoverReads = command(manager, ReadCounts);
    auto cover = reinterpret_cast<HWND>(command(manager, AddCover));
    query(cover, false);
    RECT coverRect{};
    require(GetWindowRect(cover, &coverRect) && PtInRect(&coverRect, {pt.x, pt.y}), "late window lacks overlap");
    HWND below = cover;
    while (below && below != target) below = GetWindow(below, GW_HWNDNEXT);
    require(below == target, "late window did not cover target");
    command(manager, VerifyText);
    require(command(manager, ReadCounts) == hoverReads, "extra target read while adding cover");
    checked(receiver->DragLeave(), "leave to ungranted window");
    effect = DROPEFFECT_COPY;
    require(FAILED(receiver->Drop(data.Get(), 0, pt, &effect)) && effect == DROPEFFECT_NONE, "drop after leave");
    command(manager, VerifyText);
    std::printf("after hover and leave: target read full text %llu time(s), siblings zero offers, zero insertions\n",
        static_cast<unsigned long long>(hoverReads));

    effect = DROPEFFECT_COPY;
    checked(receiver->DragEnter(data.Get(), MK_LBUTTON | MK_CONTROL, pt, &effect), "explicit reentry");
    checked(receiver->DragOver(MK_LBUTTON | MK_CONTROL, pt, &effect), "explicit over");
    checked(receiver->Drop(data.Get(), MK_CONTROL, pt, &effect), "native target drop");
    require(effect == DROPEFFECT_COPY, "drop did not return copy");
    command(manager, VerifyText, 1);
    effect = DROPEFFECT_COPY;
    require(FAILED(receiver->Drop(data.Get(), 0, pt, &effect)) && effect == DROPEFFECT_NONE, "duplicate drop");
    command(manager, VerifyText, 1);
    std::puts("direct native cross-process copy: only original control contains the exact text");

    effect = DROPEFFECT_COPY;
    checked(receiver->DragEnter(data.Get(), MK_LBUTTON | MK_CONTROL, pt, &effect), "enter before revoke");
    command(manager, RevokeTarget);
    query(target, false);
    effect = DROPEFFECT_COPY;
    require(receiver->Drop(data.Get(), 0, pt, &effect) == CO_E_OBJNOTCONNECTED && effect == DROPEFFECT_NONE,
        "retained endpoint after revoke");
    command(manager, VerifyText, 1);
    command(manager, GrantTarget);
    receiver = query(target, true);
    std::puts("revoked while the original window remained open: old endpoint refused drop");

    effect = DROPEFFECT_COPY;
    checked(receiver->DragEnter(data.Get(), MK_LBUTTON | MK_CONTROL, pt, &effect), "enter before destroy");
    auto replacement = reinterpret_cast<HWND>(command(manager, ReplaceTarget));
    query(replacement, false);
    command(manager, GrantTarget);
    auto fresh = query(replacement, true);
    effect = DROPEFFECT_COPY;
    require(receiver->Drop(data.Get(), 0, pt, &effect) == CO_E_OBJNOTCONNECTED && effect == DROPEFFECT_NONE,
        "retained endpoint after replacement");
    command(manager, VerifyText);
    effect = DROPEFFECT_COPY;
    checked(fresh->DragEnter(data.Get(), MK_LBUTTON | MK_CONTROL, pt, &effect), "fresh enter");
    checked(fresh->Drop(data.Get(), MK_CONTROL, pt, &effect), "fresh drop");
    require(effect == DROPEFFECT_COPY, "replacement did not copy");
    command(manager, VerifyText, 1);
    std::puts("destroy/recreate: stale endpoint rejected after regrant, fresh endpoint copied once");
    data.Reset();
    require(DestroyWindow(source) != FALSE, "destroy source");
}

int run(const std::wstring& ticket) {
    auto ready = CreateEventW(nullptr, TRUE, FALSE, ticket.c_str());
    require(ready && GetLastError() != ERROR_ALREADY_EXISTS, "create unique event");
    wchar_t executable[MAX_PATH]{};
    auto length = GetModuleFileNameW(nullptr, executable, ARRAYSIZE(executable));
    require(length && length < ARRAYSIZE(executable), "executable path");
    std::wstring args = L"\"" + std::wstring(executable) + L"\" serve " + ticket;
    std::wstring desktop = ticket;
    STARTUPINFOW si{sizeof(STARTUPINFOW)};
    si.lpDesktop = desktop.data();
    PROCESS_INFORMATION child{};
    require(CreateProcessW(executable, args.data(), nullptr, nullptr, FALSE, CREATE_NO_WINDOW,
        nullptr, nullptr, &si, &child) != FALSE, "start child on private desktop");
    CloseHandle(child.hThread);
    HWND manager = nullptr;
    try {
        HANDLE waits[]{ready, child.hProcess};
        require(WaitForMultipleObjects(2, waits, FALSE, 6000) == WAIT_OBJECT_0, "server ready");
        auto candidate = FindWindowW(L"AnyRemoteDropFixtureManager", ticket.c_str());
        DWORD owner = 0;
        require(candidate && GetWindowThreadProcessId(candidate, &owner) && owner == child.dwProcessId, "child identity");
        manager = candidate;
        exercise(manager);
        require(PostMessageW(manager, WM_CLOSE, 0, 0) != FALSE, "close manager");
        require(WaitForSingleObject(child.hProcess, 5000) == WAIT_OBJECT_0, "child shutdown");
        DWORD code = 1;
        require(GetExitCodeProcess(child.hProcess, &code) && code == 0, "child exit status");
    } catch (...) {
        if (manager) PostMessageW(manager, WM_CLOSE, 0, 0);
        if (WaitForSingleObject(child.hProcess, 1000) == WAIT_TIMEOUT) TerminateProcess(child.hProcess, 1);
        CloseHandle(child.hProcess);
        CloseHandle(ready);
        throw;
    }
    CloseHandle(child.hProcess);
    CloseHandle(ready);
    return 0;
}

int wmain(int argc, wchar_t** argv) {
    try {
        bool server = argc == 3 && std::wstring(argv[1]) == L"serve";
        require(argc == 1 || server, "unexpected arguments");
        auto ticket = server ? std::wstring(argv[2]) : L"AnyRemoteOwnedDrop-" + std::to_wstring(GetCurrentProcessId())
            + L"-" + std::to_wstring(GetTickCount64());
        if (!server) {
            auto desk = CreateDesktopW(ticket.c_str(), nullptr, nullptr, 0, GENERIC_ALL, nullptr);
            require(desk && SetThreadDesktop(desk), "create private desktop");
        }
        wchar_t actualDesktop[128]{};
        DWORD bytes = 0;
        require(ticket.rfind(L"AnyRemoteOwnedDrop-", 0) == 0 && GetUserObjectInformationW(
            GetThreadDesktop(GetCurrentThreadId()), UOI_NAME, actualDesktop, sizeof(actualDesktop), &bytes)
            && ticket == actualDesktop, "expected fixture's private desktop");
        checked(OleInitialize(nullptr), "OleInitialize");
        require(LoadLibraryW(L"msftedit.dll") != nullptr, "load Windows Rich Edit");
        auto result = server ? serve(ticket.c_str()) : run(ticket);
        OleUninitialize();
        return result;
    } catch (const std::exception& e) {
        std::fprintf(stderr, "failed: %s\n", e.what());
        return 1;
    }
}
