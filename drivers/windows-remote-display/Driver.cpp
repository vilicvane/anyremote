// AnyRemote remote-session display. UMDF 2.25 / IddCx 1.4.
// Lifecycle follows Microsoft's IddSampleDriver (MS-PL), commit
// 2dc3fd3a0cc84a2933f2194e7ec0871584979071. See THIRD-PARTY.txt.
#define NOMINMAX
#include <windows.h>
#include <wudfwdm.h>
#pragma warning(push)
#pragma warning(disable:4324) // WDF ABI includes explicitly aligned unions.
#include <wdf.h>
#pragma warning(pop)
#include <iddcx.h>
#include <d3d11.h>
#include <dxgi1_4.h>
#include <wrl.h>
#include <atomic>
#include <cstdio>
#include <new>
#include <initguid.h>
#include <devpkey.h>

using Microsoft::WRL::ComPtr;
static constexpr UINT Width = 3840, Height = 2160;
#ifndef ANYREMOTE_REFRESH_RATE
#define ANYREMOTE_REFRESH_RATE 120
#endif
static constexpr UINT RefreshRate = ANYREMOTE_REFRESH_RATE;
static_assert(RefreshRate >= 30 && RefreshRate <= 240, "Invalid refresh rate");
// Private remote-display control interface. Authenticated users can open it,
// and requests must originate from the session owning this remote device.
static const GUID ControlInterface = {0xc50f9cb7,0x9a82,0x4ec7,{0xa8,0x3e,0x29,0xdf,0x11,0x75,0x0d,0x92}};
static constexpr ULONG SetScaleIoctl = CTL_CODE(FILE_DEVICE_UNKNOWN, 0x801, METHOD_BUFFERED, FILE_WRITE_DATA);
// 0x802/0x803 belong to the optional frame-phase diagnostic.
static constexpr ULONG SetTopologyIoctl = CTL_CODE(FILE_DEVICE_UNKNOWN, 0x810, METHOD_BUFFERED, FILE_WRITE_DATA);
static constexpr ULONG SetMonitorScaleIoctl = CTL_CODE(FILE_DEVICE_UNKNOWN, 0x811, METHOD_BUFFERED, FILE_WRITE_DATA);
static constexpr UINT LegacyMaxMonitors = 4;
static constexpr UINT MaxMonitors = 8;
struct ScaleRequest { UINT Version, ScalePercent; };
struct TopologyRequest { UINT Version, Count, ScalePercent[LegacyMaxMonitors]; };
struct MonitorScaleRequest { UINT Version, Index, ScalePercent; };
// Physical desktop pixels; connector zero is the primary at (0,0).
struct Screen { LONG X, Y; UINT Width, Height, ScalePercent; };
struct LegacyScreenLayout { UINT Version, Count; Screen Screens[LegacyMaxMonitors]; };
struct ScreenLayout { UINT Version, Count; Screen Screens[MaxMonitors]; };
static constexpr ULONG GetScreensIoctl = CTL_CODE(FILE_DEVICE_UNKNOWN, 0x812, METHOD_BUFFERED, FILE_WRITE_DATA);
static constexpr ULONG SetScreensIoctl = CTL_CODE(FILE_DEVICE_UNKNOWN, 0x813, METHOD_BUFFERED, FILE_WRITE_DATA);
static constexpr ULONG GetScreensV2Ioctl = CTL_CODE(FILE_DEVICE_UNKNOWN, 0x814, METHOD_BUFFERED, FILE_WRITE_DATA);
static constexpr ULONG SetScreensV2Ioctl = CTL_CODE(FILE_DEVICE_UNKNOWN, 0x815, METHOD_BUFFERED, FILE_WRITE_DATA);

static bool Valid(const ScreenLayout& layout) {
    if (layout.Version != 1 || !layout.Count || layout.Count > MaxMonitors ||
        layout.Screens[0].X != 0 || layout.Screens[0].Y != 0) return false;
    for (UINT i = 0; i < layout.Count; ++i) {
        const auto& s = layout.Screens[i];
        if (!s.Width || s.Width > 16384 || !s.Height || s.Height > 16384 ||
            s.X < -65536 || s.X > 65536 || s.Y < -65536 || s.Y > 65536 ||
            s.ScalePercent < 100 || s.ScalePercent > 500) return false;
        for (UINT j = 0; j < i; ++j) {
            const auto& t = layout.Screens[j];
            if (s.X < t.X + static_cast<LONG>(t.Width) && t.X < s.X + static_cast<LONG>(s.Width) &&
                s.Y < t.Y + static_cast<LONG>(t.Height) && t.Y < s.Y + static_cast<LONG>(s.Height)) return false;
        }
    }
    return true;
}
struct DeviceContext {
    SRWLOCK lock;
    IDDCX_ADAPTER adapter;
    IDDCX_MONITOR monitors[MaxMonitors];
    DWORD session;
    UINT count, scales[MaxMonitors];
    ScreenLayout current;
};
struct AdapterContext { DeviceContext* device; };
WDF_DECLARE_CONTEXT_TYPE_WITH_NAME(DeviceContext, DeviceData);
WDF_DECLARE_CONTEXT_TYPE_WITH_NAME(AdapterContext, AdapterData);
static SRWLOCK LogLock = SRWLOCK_INIT;

static void Log(const char* event, long long value = 0, const void* object = nullptr) {
    if (!TryAcquireSRWLockExclusive(&LogLock)) return;
    wchar_t path[MAX_PATH];
    swprintf_s(path, L"C:\\ProgramData\\AnyRemoteRemoteDisplay\\driver-%lu.jsonl", GetCurrentProcessId());
    HANDLE file = CreateFileW(path, FILE_APPEND_DATA, FILE_SHARE_READ | FILE_SHARE_WRITE,
        nullptr, OPEN_ALWAYS, FILE_ATTRIBUTE_NORMAL, nullptr);
    if (file != INVALID_HANDLE_VALUE) {
        LARGE_INTEGER length{};
        if (GetFileSizeEx(file, &length) && length.QuadPart < 1024 * 1024) {
            char line[280]; DWORD written;
            int size = sprintf_s(line, "{\"event\":\"%s\",\"pid\":%lu,\"tick\":%llu,\"value\":%lld,\"object\":\"%p\"}\n",
                event, GetCurrentProcessId(), GetTickCount64(), value, object);
            WriteFile(file, line, size, &written, nullptr);
        }
        CloseHandle(file);
    }
    ReleaseSRWLockExclusive(&LogLock);
}

struct Processor {
    IDDCX_SWAPCHAIN swap;
    HANDLE available, stop = nullptr, thread = nullptr;
    LUID luid;
    DeviceContext* deviceData;
    Processor(IDDCX_SWAPCHAIN s, HANDLE a, LUID l, DeviceContext* d) : swap(s), available(a), luid(l), deviceData(d) {}
    ~Processor() {
        if (stop) SetEvent(stop);
        if (thread) { WaitForSingleObject(thread, INFINITE); CloseHandle(thread); }
        if (stop) CloseHandle(stop);
    }
    bool Start() {
        stop = CreateEventW(nullptr, TRUE, FALSE, nullptr);
        if (!stop) return false;
        thread = CreateThread(nullptr, 0, [](void* p)->DWORD {
            auto self = static_cast<Processor*>(p);
            self->Run();
            WdfObjectDelete(self->swap);
            return 0;
        }, this, 0, nullptr);
        return thread != nullptr;
    }
    void Run() {
        ComPtr<IDXGIFactory4> factory;
        ComPtr<IDXGIAdapter1> adapter;
        ComPtr<ID3D11Device> device;
        ComPtr<ID3D11DeviceContext> context;
        HRESULT hr = CreateDXGIFactory2(0, IID_PPV_ARGS(&factory));
        if (SUCCEEDED(hr)) hr = factory->EnumAdapterByLuid(luid, IID_PPV_ARGS(&adapter));
        if (SUCCEEDED(hr)) hr = D3D11CreateDevice(adapter.Get(), D3D_DRIVER_TYPE_UNKNOWN, nullptr,
            D3D11_CREATE_DEVICE_BGRA_SUPPORT, nullptr, 0, D3D11_SDK_VERSION, &device, nullptr, &context);
        if (FAILED(hr)) { Log("D3D.Failed", hr); return; }
        ComPtr<IDXGIDevice> dxgi; device.As(&dxgi);
        IDARG_IN_SWAPCHAINSETDEVICE args{}; args.pDevice = dxgi.Get();
        hr = IddCxSwapChainSetDevice(swap, &args);
        Log("Swapchain.SetDevice", hr);
        if (FAILED(hr)) return;
        UINT frames = 0;
        while (WaitForSingleObject(stop, 0) != WAIT_OBJECT_0) {
            IDARG_OUT_RELEASEANDACQUIREBUFFER buffer{};
            hr = IddCxSwapChainReleaseAndAcquireBuffer(swap, &buffer);
            if (hr == E_PENDING) {
                HANDLE handles[] = { stop, available };
                // No fixed frame clock: the OS signals actual frame availability.
                if (WaitForMultipleObjects(2, handles, FALSE, INFINITE) == WAIT_OBJECT_0 + 1) continue;
                break;
            }
            if (FAILED(hr)) break;
            ComPtr<IDXGIResource> surface; surface.Attach(buffer.MetaData.pSurface);
            ++frames;
            if (frames == 1) Log("Frame.Acquired", frames);
            // WGC transports the selected APP. Do not read back or write desktop
            // diagnostic bitmaps on the interactive frame path.
            surface.Reset();
            hr = IddCxSwapChainFinishedProcessingFrame(swap);
            if (FAILED(hr)) break;
        }
        Log("Swapchain.End", hr);
    }
};
struct MonitorContext { Processor* processor; DeviceContext* device; volatile LONG64 extent; };
WDF_DECLARE_CONTEXT_TYPE_WITH_NAME(MonitorContext, MonitorData);

static LONG64 Extent(UINT width, UINT height) {
    return static_cast<LONG64>(width) << 32 | height;
}
static void Signal(DISPLAYCONFIG_VIDEO_SIGNAL_INFO& s, bool monitor, LONG64 extent) {
    const auto width = static_cast<UINT>(extent >> 32), height = static_cast<UINT>(extent);
    s.totalSize = s.activeSize = {width, height};
    s.vSyncFreq = {RefreshRate, 1}; s.hSyncFreq = {RefreshRate * height, 1};
    s.pixelRate = (UINT64)width * height * RefreshRate;
    s.scanLineOrdering = DISPLAYCONFIG_SCANLINE_ORDERING_PROGRESSIVE;
    s.AdditionalSignalInfo.videoStandard = 255;
    s.AdditionalSignalInfo.vSyncFreqDivider = monitor ? 0 : 1;
}
static NTSTATUS DefaultModes(IDDCX_MONITOR monitor, const IDARG_IN_GETDEFAULTDESCRIPTIONMODES* in, IDARG_OUT_GETDEFAULTDESCRIPTIONMODES* out) {
    out->DefaultMonitorModeBufferOutputCount = 1; out->PreferredMonitorModeIdx = 0;
    if (in->DefaultMonitorModeBufferInputCount) {
        auto& m = in->pDefaultMonitorModes[0]; m = {}; m.Size = sizeof(m);
        m.Origin = IDDCX_MONITOR_MODE_ORIGIN_DRIVER; Signal(m.MonitorVideoSignalInfo, true, InterlockedCompareExchange64(&MonitorData(monitor)->extent, 0, 0));
    }
    return STATUS_SUCCESS;
}
static NTSTATUS ParseDescription(const IDARG_IN_PARSEMONITORDESCRIPTION*, IDARG_OUT_PARSEMONITORDESCRIPTION* out) {
    // Required callback even though these monitors deliberately have no EDID.
    out->MonitorModeBufferOutputCount = 0; out->PreferredMonitorModeIdx = 0;
    return STATUS_INVALID_PARAMETER;
}
static NTSTATUS TargetModes(IDDCX_MONITOR monitor, const IDARG_IN_QUERYTARGETMODES* in, IDARG_OUT_QUERYTARGETMODES* out) {
    out->TargetModeBufferOutputCount = 1;
    if (in->TargetModeBufferInputCount) {
        auto& m = in->pTargetModes[0]; m = {}; m.Size = sizeof(m);
        Signal(m.TargetVideoSignalInfo.targetVideoSignalInfo, false, InterlockedCompareExchange64(&MonitorData(monitor)->extent, 0, 0));
    }
    return STATUS_SUCCESS;
}
static NTSTATUS PhysicalSize(IDDCX_MONITOR, IDARG_OUT_MONITORGETPHYSICALSIZE* out) {
    out->PhysicalWidth = 340; out->PhysicalHeight = 190; return STATUS_SUCCESS;
}
static NTSTATUS Assign(IDDCX_MONITOR monitor, const IDARG_IN_SETSWAPCHAIN* in) {
    Log("Swapchain.Assign");
    auto data = MonitorData(monitor);
    delete data->processor; data->processor = nullptr;
    auto p = new(std::nothrow) Processor(in->hSwapChain, in->hNextSurfaceAvailable, in->RenderAdapterLuid, data->device);
    if (!p || !p->Start()) { delete p; return STATUS_INSUFFICIENT_RESOURCES; }
    data->processor = p; return STATUS_SUCCESS;
}
static NTSTATUS Unassign(IDDCX_MONITOR monitor) {
    Log("Swapchain.Unassign");
    auto data = MonitorData(monitor); delete data->processor; data->processor = nullptr;
    return STATUS_SUCCESS;
}
static NTSTATUS Commit(IDDCX_ADAPTER, const IDARG_IN_COMMITMODES* in) {
    Log("Adapter.CommitModes", in->PathCount); return STATUS_SUCCESS;
}
static NTSTATUS CreateMonitor(DeviceContext* data, UINT index, LONG64 extent) {
    WDF_OBJECT_ATTRIBUTES attrs; WDF_OBJECT_ATTRIBUTES_INIT_CONTEXT_TYPE(&attrs, MonitorContext);
    attrs.EvtCleanupCallback = [](WDFOBJECT obj) { delete MonitorData(obj)->processor; MonitorData(obj)->processor = nullptr; };
    IDDCX_MONITOR_INFO info{}; info.Size = sizeof(info);
    info.MonitorType = DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INDIRECT_WIRED;
    info.ConnectorIndex = index;
    info.MonitorDescription.Size = sizeof(info.MonitorDescription);
    info.MonitorDescription.Type = IDDCX_MONITOR_DESCRIPTION_TYPE_EDID;
    info.MonitorContainerId = {0x95677547 + index,0xd88a,0x4f3e,{0x94,0xe3,0xd1,0x9b,0xc4,0x65,0x84,0xa5}};
    IDARG_IN_MONITORCREATE create{}; create.ObjectAttributes = &attrs; create.pMonitorInfo = &info;
    IDARG_OUT_MONITORCREATE created{};
    NTSTATUS status = IddCxMonitorCreate(data->adapter, &create, &created);
    Log("Monitor.Create", status); if (!NT_SUCCESS(status)) return status;
    MonitorData(created.MonitorObject)->device = data;
    InterlockedExchange64(&MonitorData(created.MonitorObject)->extent, extent);
    IDARG_OUT_MONITORARRIVAL arrival{};
    status = IddCxMonitorArrival(created.MonitorObject, &arrival);
    Log("Monitor.Arrival", status);
    if (!NT_SUCCESS(status)) { WdfObjectDelete(created.MonitorObject); return status; }
    data->monitors[index] = created.MonitorObject;
    return STATUS_SUCCESS;
}
// Caller holds the configuration lock. Each update describes the whole session;
// independent APP hosts must not race to replace only their own display path.
static NTSTATUS PublishScreens(DeviceContext* data, const ScreenLayout& layout) {
    const UINT count = layout.Count;
    IDDCX_DISPLAYCONFIGPATH paths[MaxMonitors]{};
    for (UINT i = 0; i < count; ++i) {
        const auto& screen = layout.Screens[i];
        const auto extent = Extent(screen.Width, screen.Height);
        // An EDID-less monitor publishes its monitor-mode list at arrival.
        // Updating target modes alone cannot change that list on IddCx 1.4.
        // Re-enumerate this connector only when its pixel extent changes.
        if (data->monitors[i] && MonitorData(data->monitors[i])->extent != extent) {
            auto old = data->monitors[i];
            NTSTATUS status = IddCxMonitorDeparture(old);
            Log("Monitor.Departure", status);
            if (!NT_SUCCESS(status)) return status;
            data->monitors[i] = nullptr;
        }
        if (!data->monitors[i]) {
            NTSTATUS status = CreateMonitor(data, i, extent);
            if (!NT_SUCCESS(status)) return status;
        }
        auto& path = paths[i]; path.Size = sizeof(path); path.MonitorObject = data->monitors[i];
        path.Position = {screen.X, screen.Y};
        path.Resolution = {screen.Width, screen.Height}; path.Rotation = DISPLAYCONFIG_ROTATION_IDENTITY;
        path.RefreshRate = {RefreshRate, 1}; path.VSyncFreqDivider = 1; path.MonitorScaleFactor = screen.ScalePercent;
    }
    IDARG_IN_ADAPTERDISPLAYCONFIGUPDATE config{}; config.PathCount = count; config.pPaths = paths;
    NTSTATUS status = IddCxAdapterDisplayConfigUpdate(data->adapter, &config);
    if (NT_SUCCESS(status)) {
        data->count = count;
        for (UINT i = 0; i < count; ++i) data->scales[i] = layout.Screens[i].ScalePercent;
        data->current = layout;
    }
    // Omitted paths are disabled by IddCx. Keep monitor identities until device
    // teardown, so a subsequent topology update reuses the same monitor objects.
    Log("Adapter.PathCountRequested", count); Log("Adapter.DisplayConfig", status);
    return status;
}
static NTSTATUS ConfigureScreens(DeviceContext* data, const ScreenLayout& layout) {
    const auto original = data->current;
    NTSTATUS result = PublishScreens(data, layout);
    if (!NT_SUCCESS(result) && original.Count) {
        NTSTATUS restored = PublishScreens(data, original);
        Log("Adapter.Rollback", restored);
        if (!NT_SUCCESS(restored)) data->count = 0;
    }
    return result;
}
static NTSTATUS Configure(DeviceContext* data, UINT count, const UINT* scales) {
    ScreenLayout layout = data->current;
    for (UINT i = 0; i < count; ++i) {
        if (i >= layout.Count) layout.Screens[i] = {static_cast<LONG>(i * Width), 0, Width, Height, 100};
        layout.Screens[i].ScalePercent = scales[i];
    }
    layout.Version = 1; layout.Count = count;
    return Valid(layout) ? ConfigureScreens(data, layout) : STATUS_INVALID_PARAMETER;
}
static void DeviceControl(WDFDEVICE device, WDFREQUEST request, size_t, size_t length, ULONG code) {
    auto data = DeviceData(device);
    // Identification reads the original caller's token without requiring the
    // low-privilege UMDF host to open a process belonging to another user.
    DWORD session = MAXDWORD;
    NTSTATUS status = WdfRequestImpersonate(request, SecurityIdentification,
        [](WDFREQUEST, void* context) {
            HANDLE token;
            if (OpenThreadToken(GetCurrentThread(), TOKEN_QUERY, TRUE, &token)) {
                DWORD bytes;
                if (!GetTokenInformation(token, TokenSessionId, context, sizeof(DWORD), &bytes))
                    *static_cast<DWORD*>(context) = MAXDWORD;
                CloseHandle(token);
            }
        }, &session);
    Log("Control.CallerSession", session);
    if (NT_SUCCESS(status) && session == data->session) {
        if (code == GetScreensV2Ioctl) {
            ScreenLayout* out = nullptr;
            status = WdfRequestRetrieveOutputBuffer(request, sizeof(ScreenLayout), reinterpret_cast<void**>(&out), nullptr);
            if (NT_SUCCESS(status)) {
                AcquireSRWLockShared(&data->lock);
                if (!data->adapter || !data->count) status = STATUS_DEVICE_NOT_READY;
                else *out = data->current;
                ReleaseSRWLockShared(&data->lock);
            }
            WdfRequestCompleteWithInformation(request, status, NT_SUCCESS(status) ? sizeof(ScreenLayout) : 0);
            return;
        }
        if (code == SetScreensV2Ioctl) {
            ScreenLayout* in = nullptr;
            status = WdfRequestRetrieveInputBuffer(request, sizeof(ScreenLayout), reinterpret_cast<void**>(&in), nullptr);
            if (NT_SUCCESS(status)) {
                if (length != sizeof(ScreenLayout) || !Valid(*in)) status = STATUS_INVALID_PARAMETER;
                else {
                    AcquireSRWLockExclusive(&data->lock);
                    status = data->adapter ? ConfigureScreens(data, *in) : STATUS_DEVICE_NOT_READY;
                    ReleaseSRWLockExclusive(&data->lock);
                }
            }
            WdfRequestComplete(request, status);
            return;
        }
        if (code == GetScreensIoctl) {
            LegacyScreenLayout* out = nullptr;
            status = WdfRequestRetrieveOutputBuffer(request, sizeof(LegacyScreenLayout), reinterpret_cast<void**>(&out), nullptr);
            if (NT_SUCCESS(status)) {
                AcquireSRWLockShared(&data->lock);
                if (!data->adapter || !data->count) status = STATUS_DEVICE_NOT_READY;
                else if (data->count > LegacyMaxMonitors) status = STATUS_BUFFER_TOO_SMALL;
                else {
                    out->Version = data->current.Version;
                    out->Count = data->current.Count;
                    for (UINT i = 0; i < LegacyMaxMonitors; ++i) out->Screens[i] = data->current.Screens[i];
                }
                ReleaseSRWLockShared(&data->lock);
            }
            WdfRequestCompleteWithInformation(request, status, NT_SUCCESS(status) ? sizeof(LegacyScreenLayout) : 0);
            return;
        }
        if (code == SetScreensIoctl) {
            LegacyScreenLayout* in = nullptr;
            status = WdfRequestRetrieveInputBuffer(request, sizeof(LegacyScreenLayout), reinterpret_cast<void**>(&in), nullptr);
            if (NT_SUCCESS(status)) {
                if (length != sizeof(LegacyScreenLayout) || !in->Count || in->Count > LegacyMaxMonitors) {
                    status = STATUS_INVALID_PARAMETER;
                } else {
                    ScreenLayout expanded{};
                    expanded.Version = in->Version;
                    expanded.Count = in->Count;
                    for (UINT i = 0; i < in->Count; ++i) expanded.Screens[i] = in->Screens[i];
                    if (!Valid(expanded)) status = STATUS_INVALID_PARAMETER;
                    else {
                        AcquireSRWLockExclusive(&data->lock);
                        status = data->adapter ? ConfigureScreens(data, expanded) : STATUS_DEVICE_NOT_READY;
                        ReleaseSRWLockExclusive(&data->lock);
                    }
                }
            }
            WdfRequestComplete(request, status);
            return;
        }
        if (code == SetMonitorScaleIoctl) {
            MonitorScaleRequest* input = nullptr;
            status = WdfRequestRetrieveInputBuffer(request, sizeof(MonitorScaleRequest), reinterpret_cast<void**>(&input), nullptr);
            if (NT_SUCCESS(status)) {
                if (length != sizeof(MonitorScaleRequest) || input->Version != 1 || input->ScalePercent < 100 || input->ScalePercent > 500)
                    status = STATUS_INVALID_PARAMETER;
                else {
                    AcquireSRWLockExclusive(&data->lock);
                    if (!data->adapter) status = STATUS_DEVICE_NOT_READY;
                    else if (input->Index >= data->count) status = STATUS_INVALID_PARAMETER;
                    else if (data->scales[input->Index] == input->ScalePercent) status = STATUS_SUCCESS;
                    else {
                        UINT scales[MaxMonitors];
                        for (UINT i = 0; i < data->count; ++i) scales[i] = data->scales[i];
                        scales[input->Index] = input->ScalePercent;
                        status = Configure(data, data->count, scales);
                    }
                    ReleaseSRWLockExclusive(&data->lock);
                }
            }
            Log("Control.MonitorScaleResult", status);
            WdfRequestComplete(request, status);
            return;
        }
        if (code == SetTopologyIoctl) {
            TopologyRequest* input = nullptr;
            status = WdfRequestRetrieveInputBuffer(request, sizeof(TopologyRequest), reinterpret_cast<void**>(&input), nullptr);
            if (NT_SUCCESS(status)) {
                bool valid = length == sizeof(TopologyRequest) && input->Version == 1 && input->Count >= 1 && input->Count <= LegacyMaxMonitors;
                if (valid) for (UINT i = 0; i < input->Count; ++i)
                    valid = valid && input->ScalePercent[i] >= 100 && input->ScalePercent[i] <= 500;
                if (!valid) status = STATUS_INVALID_PARAMETER;
                else {
                    AcquireSRWLockExclusive(&data->lock);
                    status = data->adapter ? Configure(data, input->Count, input->ScalePercent) : STATUS_DEVICE_NOT_READY;
                    ReleaseSRWLockExclusive(&data->lock);
                }
            }
            Log("Control.TopologyResult", status);
            WdfRequestComplete(request, status);
            return;
        }
        ScaleRequest* input = nullptr;
        status = WdfRequestRetrieveInputBuffer(request, sizeof(ScaleRequest), reinterpret_cast<void**>(&input), nullptr);
        if (NT_SUCCESS(status)) {
            if (code != SetScaleIoctl || length != sizeof(ScaleRequest) || input->Version != 1 ||
                input->ScalePercent < 100 || input->ScalePercent > 500) status = STATUS_INVALID_PARAMETER;
            else {
                AcquireSRWLockExclusive(&data->lock);
                if (!data->adapter || !data->count) status = STATUS_DEVICE_NOT_READY;
                else if (data->count != 1) status = STATUS_INVALID_DEVICE_STATE;
                else if (data->scales[0] == input->ScalePercent) status = STATUS_SUCCESS;
                else status = Configure(data, 1, &input->ScalePercent);
                ReleaseSRWLockExclusive(&data->lock);
            }
        }
    } else if (NT_SUCCESS(status)) status = STATUS_ACCESS_DENIED;
    Log("Control.ScaleResult", status);
    WdfRequestComplete(request, status);
}
static NTSTATUS AdapterReady(IDDCX_ADAPTER adapter, const IDARG_IN_ADAPTER_INIT_FINISHED* in) {
    Log("Adapter.Ready", in->AdapterInitStatus);
    if (!NT_SUCCESS(in->AdapterInitStatus)) return in->AdapterInitStatus;
    auto data = AdapterData(adapter)->device;
    if (!data) return STATUS_DEVICE_NOT_READY;
    AcquireSRWLockExclusive(&data->lock);
    data->adapter = adapter;
    const UINT scale = 100;
    NTSTATUS status = Configure(data, 1, &scale);
    ReleaseSRWLockExclusive(&data->lock);
    return status;
}
static NTSTATUS PowerOn(WDFDEVICE device, WDF_POWER_DEVICE_STATE) {
    IDDCX_ADAPTER_CAPS caps{}; caps.Size = sizeof(caps); caps.MaxMonitorsSupported = MaxMonitors;
    caps.Flags = (IDDCX_ADAPTER_FLAGS)(IDDCX_ADAPTER_FLAGS_REMOTE_SESSION_DRIVER | IDDCX_ADAPTER_FLAGS_USE_SMALLEST_MODE);
    auto& d = caps.EndPointDiagnostics; d.Size = sizeof(d);
    d.GammaSupport = IDDCX_FEATURE_IMPLEMENTATION_NONE; d.TransmissionType = IDDCX_TRANSMISSION_TYPE_WIRED_OTHER;
    d.pEndPointFriendlyName = L"AnyRemote Remote Display";
    d.pEndPointManufacturerName = L"AnyRemote"; d.pEndPointModelName = L"Remote session display";
    IDDCX_ENDPOINT_VERSION version{}; version.Size = sizeof(version); version.MajorVer = 1;
    d.pFirmwareVersion = d.pHardwareVersion = &version;
    IDARG_IN_ADAPTER_INIT args{}; args.WdfDevice = device; args.pCaps = &caps;
    WDF_OBJECT_ATTRIBUTES attrs; WDF_OBJECT_ATTRIBUTES_INIT_CONTEXT_TYPE(&attrs, AdapterContext);
    args.ObjectAttributes = &attrs;
    IDARG_OUT_ADAPTER_INIT out{};
    NTSTATUS status = IddCxAdapterInitAsync(&args, &out);
    Log("Adapter.Init", status, out.AdapterObject);
    if (NT_SUCCESS(status)) {
        // A class-extension failure has been observed to return success without
        // an adapter. Keep it an explicit initialization failure; never hand a
        // null object to WDF. The trace retains the underlying native result.
        if (!out.AdapterObject) return STATUS_UNSUCCESSFUL;
        AdapterData(out.AdapterObject)->device = DeviceData(device);
    }
    return status;
}
static NTSTATUS PowerOff(WDFDEVICE device, WDF_POWER_DEVICE_STATE) {
    auto data = DeviceData(device);
    AcquireSRWLockExclusive(&data->lock);
    data->adapter = nullptr; data->count = 0; data->current = {};
    for (auto& monitor : data->monitors) monitor = nullptr;
    ReleaseSRWLockExclusive(&data->lock);
    return STATUS_SUCCESS;
}
static NTSTATUS AddDevice(WDFDRIVER, PWDFDEVICE_INIT init) {
    Log("Device.Add");
    WDF_PNPPOWER_EVENT_CALLBACKS power; WDF_PNPPOWER_EVENT_CALLBACKS_INIT(&power);
    power.EvtDeviceD0Entry = PowerOn;
    power.EvtDeviceD0Exit = PowerOff;
    WdfDeviceInitSetPnpPowerEventCallbacks(init, &power);
    IDD_CX_CLIENT_CONFIG config; IDD_CX_CLIENT_CONFIG_INIT(&config);
    // IddCx owns IOCTL dispatch. Its callback receives vendor control requests;
    // a separate WDF default queue does not receive these requests.
    config.EvtIddCxDeviceIoControl = DeviceControl;
    config.EvtIddCxAdapterInitFinished = AdapterReady; config.EvtIddCxAdapterCommitModes = Commit;
    config.EvtIddCxParseMonitorDescription = ParseDescription;
    config.EvtIddCxMonitorGetDefaultDescriptionModes = DefaultModes; config.EvtIddCxMonitorQueryTargetModes = TargetModes;
    config.EvtIddCxMonitorGetPhysicalSize = PhysicalSize;
    config.EvtIddCxMonitorAssignSwapChain = Assign; config.EvtIddCxMonitorUnassignSwapChain = Unassign;
    NTSTATUS status = IddCxDeviceInitConfig(init, &config); Log("Device.InitConfig", status);
    if (!NT_SUCCESS(status)) return status;
    WDFDEVICE device;
    WDF_OBJECT_ATTRIBUTES attrs; WDF_OBJECT_ATTRIBUTES_INIT_CONTEXT_TYPE(&attrs, DeviceContext);
    status = WdfDeviceCreate(&init, &attrs, &device);
    if (!NT_SUCCESS(status)) return status;
    WDF_DEVICE_PROPERTY_DATA property; WDF_DEVICE_PROPERTY_DATA_INIT(&property, &DEVPKEY_Device_InstanceId);
    WDFMEMORY memory; DEVPROPTYPE type;
    status = WdfDeviceAllocAndQueryPropertyEx(device, &property, PagedPool, WDF_NO_OBJECT_ATTRIBUTES, &memory, &type);
    if (!NT_SUCCESS(status)) return status;
    size_t bytes; auto instance = static_cast<const wchar_t*>(WdfMemoryGetBuffer(memory, &bytes));
    DWORD session = 0; wchar_t extra = 0;
    const wchar_t* prefix = L"SWD\\REMOTEDISPLAYENUM\\ANYREMOTE_REMOTEDISPLAY&SESSIONID_";
    bool valid = type == DEVPROP_TYPE_STRING && bytes >= sizeof(wchar_t) &&
        instance[bytes / sizeof(wchar_t) - 1] == 0 &&
        _wcsnicmp(instance, prefix, wcslen(prefix)) == 0 &&
        swscanf_s(instance + wcslen(prefix), L"%lx%c", &session, &extra, 1) == 1 && session > 0;
    WdfObjectDelete(memory);
    if (!valid) return STATUS_ACCESS_DENIED;
    DeviceData(device)->session = session;
    status = WdfDeviceCreateDeviceInterface(device, &ControlInterface, nullptr);
    if (NT_SUCCESS(status)) status = IddCxDeviceInitialize(device);
    Log("Device.Initialize", status); return status;
}
extern "C" NTSTATUS DriverEntry(PDRIVER_OBJECT object, PUNICODE_STRING path) {
    Log("Driver.Entry");
    WDF_DRIVER_CONFIG config; WDF_DRIVER_CONFIG_INIT(&config, AddDevice);
    return WdfDriverCreate(object, path, WDF_NO_OBJECT_ATTRIBUTES, &config, WDF_NO_HANDLE);
}
