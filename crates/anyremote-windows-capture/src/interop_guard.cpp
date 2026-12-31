#include <windows.h>

namespace {

// Matches `IGraphicsCaptureItemInterop : IUnknown` in
// `windows.graphics.capture.interop.h`.
struct GraphicsCaptureItemInteropVtbl {
    HRESULT(STDMETHODCALLTYPE* QueryInterface)(void*, const GUID*, void**);
    ULONG(STDMETHODCALLTYPE* AddRef)(void*);
    ULONG(STDMETHODCALLTYPE* Release)(void*);
    HRESULT(STDMETHODCALLTYPE* CreateForWindow)(void*, HWND, const GUID*, void**);
    HRESULT(STDMETHODCALLTYPE* CreateForMonitor)(void*, HMONITOR, const GUID*, void**);
};

}  // namespace

// Windows 10 (Build 19041-19045) `Windows.Graphics.Capture.dll` leaks an
// uncaught C++ `winrt::hresult_error` (0xE06D7363) across the COM ABI boundary
// when `CreateForWindow` rejects owned dialogs (`GW_OWNER`), `WS_EX_TOOLWINDOW`
// popups, or `#32768` menus. Catching it in C++ destroys the exception object
// cleanly instead of letting Rust MSVC abort with "cannot catch foreign
// exceptions".
extern "C" HRESULT anyremote_wgc_create_for_window(
    void* interop,
    HWND hwnd,
    const GUID* iid,
    void** out) {
    if (!interop || !iid || !out) {
        return E_INVALIDARG;
    }
    *out = nullptr;
    try {
        auto* vtbl = *reinterpret_cast<GraphicsCaptureItemInteropVtbl**>(interop);
        return vtbl->CreateForWindow(interop, hwnd, iid, out);
    } catch (...) {
        *out = nullptr;
        return E_INVALIDARG;
    }
}

extern "C" HRESULT anyremote_wgc_create_for_monitor(
    void* interop,
    HMONITOR monitor,
    const GUID* iid,
    void** out) {
    if (!interop || !iid || !out) {
        return E_INVALIDARG;
    }
    *out = nullptr;
    try {
        auto* vtbl = *reinterpret_cast<GraphicsCaptureItemInteropVtbl**>(interop);
        return vtbl->CreateForMonitor(interop, monitor, iid, out);
    } catch (...) {
        *out = nullptr;
        return E_INVALIDARG;
    }
}
