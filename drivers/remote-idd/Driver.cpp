// Dedicated ANYREMOTE-LAB experiment. UMDF 2.25 / IddCx 1.4.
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
static_assert(RefreshRate >= 30 && RefreshRate <= 240, "Invalid lab refresh rate");
#ifdef ANYREMOTE_PHASE_PROBE
#include "PhaseProbe.h"
#endif
// Shared with src/remote_display.rs. Only the fixed lab account can open it,
// and requests must originate from the session owning this remote device.
static const GUID ControlInterface = {0x6728b82e,0x105e,0x4fa7,{0xb6,0x94,0x24,0x9d,0xd4,0x8b,0xf1,0x20}};
static constexpr ULONG SetScaleIoctl = CTL_CODE(FILE_DEVICE_UNKNOWN, 0x801, METHOD_BUFFERED, FILE_WRITE_DATA);
// 0x802/0x803 belong to the optional frame-phase diagnostic.
static constexpr ULONG SetTopologyIoctl = CTL_CODE(FILE_DEVICE_UNKNOWN, 0x810, METHOD_BUFFERED, FILE_WRITE_DATA);
static constexpr ULONG SetMonitorScaleIoctl = CTL_CODE(FILE_DEVICE_UNKNOWN, 0x811, METHOD_BUFFERED, FILE_WRITE_DATA);
static constexpr UINT MaxMonitors = 4;
struct ScaleRequest { UINT Version, ScalePercent; };
struct TopologyRequest { UINT Version, Count, ScalePercent[MaxMonitors]; };
struct MonitorScaleRequest { UINT Version, Index, ScalePercent; };
struct DeviceContext {
    SRWLOCK lock;
    IDDCX_ADAPTER adapter;
    IDDCX_MONITOR monitors[MaxMonitors];
    DWORD session;
    UINT count, scales[MaxMonitors];
#ifdef ANYREMOTE_PHASE_PROBE
    PhaseProbeState phase;
#endif
};
struct AdapterContext { DeviceContext* device; };
WDF_DECLARE_CONTEXT_TYPE_WITH_NAME(DeviceContext, DeviceData);
WDF_DECLARE_CONTEXT_TYPE_WITH_NAME(AdapterContext, AdapterData);
static SRWLOCK LogLock = SRWLOCK_INIT;

static void Log(const char* event, long long value = 0) {
    if (!TryAcquireSRWLockExclusive(&LogLock)) return;
    wchar_t path[MAX_PATH];
    swprintf_s(path, L"C:\\ProgramData\\AnyRemoteLabRemoteIdd\\driver-%lu.jsonl", GetCurrentProcessId());
    HANDLE file = CreateFileW(path, FILE_APPEND_DATA, FILE_SHARE_READ | FILE_SHARE_WRITE,
        nullptr, OPEN_ALWAYS, FILE_ATTRIBUTE_NORMAL, nullptr);
    if (file != INVALID_HANDLE_VALUE) {
        LARGE_INTEGER length{};
        if (GetFileSizeEx(file, &length) && length.QuadPart < 1024 * 1024) {
            char line[240]; DWORD written;
            int size = sprintf_s(line, "{\"event\":\"%s\",\"pid\":%lu,\"tick\":%llu,\"value\":%lld}\n",
                event, GetCurrentProcessId(), GetTickCount64(), value);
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
    void SaveFrame(ID3D11Device* device, ID3D11DeviceContext* context, IDXGIResource* resource, UINT number) {
        ComPtr<ID3D11Texture2D> texture, staging;
        if (FAILED(resource->QueryInterface(IID_PPV_ARGS(&texture)))) return;
        D3D11_TEXTURE2D_DESC desc{}; texture->GetDesc(&desc);
        if (desc.Width > 4096 || desc.Height > 4096 || desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM) {
            Log("Frame.UnsupportedFormat", desc.Format); return;
        }
        desc.Usage = D3D11_USAGE_STAGING; desc.BindFlags = 0;
        desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ; desc.MiscFlags = 0;
        if (FAILED(device->CreateTexture2D(&desc, nullptr, &staging))) return;
        context->CopyResource(staging.Get(), texture.Get());
        D3D11_MAPPED_SUBRESOURCE map{};
        if (FAILED(context->Map(staging.Get(), 0, D3D11_MAP_READ, 0, &map))) return;
        wchar_t path[MAX_PATH];
        swprintf_s(path, L"C:\\ProgramData\\AnyRemoteLabRemoteIdd\\frame-%lu-%u.bmp", GetCurrentProcessId(), number);
        HANDLE file = CreateFileW(path, GENERIC_WRITE, FILE_SHARE_READ, nullptr, CREATE_ALWAYS, 0, nullptr);
        if (file != INVALID_HANDLE_VALUE) {
            BITMAPFILEHEADER head{}; BITMAPINFOHEADER info{};
            info.biSize = sizeof(info); info.biWidth = desc.Width; info.biHeight = -(LONG)desc.Height;
            info.biPlanes = 1; info.biBitCount = 32; info.biSizeImage = desc.Width * desc.Height * 4;
            head.bfType = 0x4d42; head.bfOffBits = sizeof(head) + sizeof(info);
            head.bfSize = head.bfOffBits + info.biSizeImage;
            DWORD n; bool ok = WriteFile(file, &head, sizeof(head), &n, nullptr) && n == sizeof(head);
            ok = ok && WriteFile(file, &info, sizeof(info), &n, nullptr) && n == sizeof(info);
            for (UINT y = 0; ok && y < desc.Height; ++y)
                ok = WriteFile(file, (BYTE*)map.pData + y * map.RowPitch, desc.Width * 4, &n, nullptr) && n == desc.Width * 4;
            CloseHandle(file);
            Log(ok ? "Frame.Saved" : "Frame.SaveFailed", number);
        }
        context->Unmap(staging.Get(), 0);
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
#ifdef ANYREMOTE_PHASE_PROBE
        PhaseGate gate(&deviceData->phase);
#endif
        while (WaitForSingleObject(stop, 0) != WAIT_OBJECT_0) {
#ifdef ANYREMOTE_PHASE_PROBE
            auto experiment = gate.Config(); UINT waitError = 0;
            UINT64 gateTarget = gate.Wait(experiment,2,stop,waitError);
            if (waitError == ERROR_CANCELLED) break;
#endif
            IDARG_OUT_RELEASEANDACQUIREBUFFER buffer{};
            hr = IddCxSwapChainReleaseAndAcquireBuffer(swap, &buffer);
            if (hr == E_PENDING) {
                HANDLE handles[] = { stop, available };
                // No fixed frame clock: the OS signals actual frame availability.
                if (WaitForMultipleObjects(2, handles, FALSE, INFINITE) == WAIT_OBJECT_0 + 1) continue;
                break;
            }
            if (FAILED(hr)) break;
#ifdef ANYREMOTE_PHASE_PROBE
            const UINT64 acquired = PhaseQpc();
#endif
            ComPtr<IDXGIResource> surface; surface.Attach(buffer.MetaData.pSurface);
            ++frames;
            if (frames == 1) Log("Frame.Acquired", frames);
            // WGC transports the selected APP. Do not read back or write desktop
            // diagnostic bitmaps on the interactive frame path.
            surface.Reset();
#ifdef ANYREMOTE_PHASE_PROBE
            if (experiment.Mode == 1) gateTarget = gate.Wait(experiment,1,stop,waitError);
#endif
            hr = IddCxSwapChainFinishedProcessingFrame(swap);
#ifdef ANYREMOTE_PHASE_PROBE
            gate.Record(experiment,buffer.MetaData.PresentationFrameNumber,acquired,
                buffer.MetaData.PresentDisplayQPCTime,PhaseQpc(),gateTarget,waitError);
#endif
            if (FAILED(hr)) break;
        }
        Log("Swapchain.End", hr);
    }
};
struct MonitorContext { Processor* processor; DeviceContext* device; };
WDF_DECLARE_CONTEXT_TYPE_WITH_NAME(MonitorContext, MonitorData);

static void Signal(DISPLAYCONFIG_VIDEO_SIGNAL_INFO& s, bool monitor) {
    s.totalSize = s.activeSize = {Width, Height};
    s.vSyncFreq = {RefreshRate, 1}; s.hSyncFreq = {RefreshRate * Height, 1};
    s.pixelRate = (UINT64)Width * Height * RefreshRate;
    s.scanLineOrdering = DISPLAYCONFIG_SCANLINE_ORDERING_PROGRESSIVE;
    s.AdditionalSignalInfo.videoStandard = 255;
    s.AdditionalSignalInfo.vSyncFreqDivider = monitor ? 0 : 1;
}
static NTSTATUS DefaultModes(IDDCX_MONITOR, const IDARG_IN_GETDEFAULTDESCRIPTIONMODES* in, IDARG_OUT_GETDEFAULTDESCRIPTIONMODES* out) {
    out->DefaultMonitorModeBufferOutputCount = 1; out->PreferredMonitorModeIdx = 0;
    if (in->DefaultMonitorModeBufferInputCount) {
        auto& m = in->pDefaultMonitorModes[0]; m = {}; m.Size = sizeof(m);
        m.Origin = IDDCX_MONITOR_MODE_ORIGIN_DRIVER; Signal(m.MonitorVideoSignalInfo, true);
    }
    return STATUS_SUCCESS;
}
static NTSTATUS ParseDescription(const IDARG_IN_PARSEMONITORDESCRIPTION*, IDARG_OUT_PARSEMONITORDESCRIPTION* out) {
    // Required callback even though these monitors deliberately have no EDID.
    out->MonitorModeBufferOutputCount = 0; out->PreferredMonitorModeIdx = 0;
    return STATUS_INVALID_PARAMETER;
}
static NTSTATUS TargetModes(IDDCX_MONITOR, const IDARG_IN_QUERYTARGETMODES* in, IDARG_OUT_QUERYTARGETMODES* out) {
    out->TargetModeBufferOutputCount = 1;
    if (in->TargetModeBufferInputCount) {
        auto& m = in->pTargetModes[0]; m = {}; m.Size = sizeof(m);
        Signal(m.TargetVideoSignalInfo.targetVideoSignalInfo, false);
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
static NTSTATUS CreateMonitor(DeviceContext* data, UINT index) {
    WDF_OBJECT_ATTRIBUTES attrs; WDF_OBJECT_ATTRIBUTES_INIT_CONTEXT_TYPE(&attrs, MonitorContext);
    attrs.EvtCleanupCallback = [](WDFOBJECT obj) { delete MonitorData(obj)->processor; MonitorData(obj)->processor = nullptr; };
    IDDCX_MONITOR_INFO info{}; info.Size = sizeof(info);
    info.MonitorType = DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INDIRECT_WIRED;
    info.ConnectorIndex = index;
    info.MonitorDescription.Size = sizeof(info.MonitorDescription);
    info.MonitorDescription.Type = IDDCX_MONITOR_DESCRIPTION_TYPE_EDID;
    info.MonitorContainerId = {0x3b4c80e6 + index,0x6e92,0x4ff4,{0xae,0x67,0x1c,0x4e,0x59,0x8d,0x77,0x19}};
    IDARG_IN_MONITORCREATE create{}; create.ObjectAttributes = &attrs; create.pMonitorInfo = &info;
    IDARG_OUT_MONITORCREATE created{};
    NTSTATUS status = IddCxMonitorCreate(data->adapter, &create, &created);
    Log("Monitor.Create", status); if (!NT_SUCCESS(status)) return status;
    MonitorData(created.MonitorObject)->device = data;
    IDARG_OUT_MONITORARRIVAL arrival{};
    status = IddCxMonitorArrival(created.MonitorObject, &arrival);
    Log("Monitor.Arrival", status);
    if (!NT_SUCCESS(status)) { WdfObjectDelete(created.MonitorObject); return status; }
    data->monitors[index] = created.MonitorObject;
    return STATUS_SUCCESS;
}
// Caller holds the configuration lock. Each update describes the whole session;
// independent APP hosts must not race to replace only their own display path.
static NTSTATUS Configure(DeviceContext* data, UINT count, const UINT* scales) {
    IDDCX_DISPLAYCONFIGPATH paths[MaxMonitors]{};
    for (UINT i = 0; i < count; ++i) {
        if (!data->monitors[i]) {
            NTSTATUS status = CreateMonitor(data, i);
            if (!NT_SUCCESS(status)) return status;
        }
        auto& path = paths[i]; path.Size = sizeof(path); path.MonitorObject = data->monitors[i];
        path.Position = {static_cast<LONG>(i * Width), 0};
        path.Resolution = {Width, Height}; path.Rotation = DISPLAYCONFIG_ROTATION_IDENTITY;
        path.RefreshRate = {RefreshRate, 1}; path.VSyncFreqDivider = 1; path.MonitorScaleFactor = scales[i];
    }
    IDARG_IN_ADAPTERDISPLAYCONFIGUPDATE config{}; config.PathCount = count; config.pPaths = paths;
    NTSTATUS status = IddCxAdapterDisplayConfigUpdate(data->adapter, &config);
    if (NT_SUCCESS(status)) {
        data->count = count;
        for (UINT i = 0; i < count; ++i) data->scales[i] = scales[i];
    }
    // Omitted paths are disabled by IddCx. Keep monitor identities until device
    // teardown, so a subsequent topology update reuses the same monitor objects.
    Log("Adapter.PathCountRequested", count); Log("Adapter.DisplayConfig", status);
    return status;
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
#ifdef ANYREMOTE_PHASE_PROBE
        if (PhaseControl(data->phase,request,length,code)) return;
#endif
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
                bool valid = length == sizeof(TopologyRequest) && input->Version == 1 && input->Count >= 1 && input->Count <= MaxMonitors;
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
    d.pEndPointFriendlyName = L"AnyRemote Lab Remote Display";
    d.pEndPointManufacturerName = L"AnyRemote Lab"; d.pEndPointModelName = L"Remote session experiment";
    IDDCX_ENDPOINT_VERSION version{}; version.Size = sizeof(version); version.MajorVer = 11;
    d.pFirmwareVersion = d.pHardwareVersion = &version;
    IDARG_IN_ADAPTER_INIT args{}; args.WdfDevice = device; args.pCaps = &caps;
    WDF_OBJECT_ATTRIBUTES attrs; WDF_OBJECT_ATTRIBUTES_INIT_CONTEXT_TYPE(&attrs, AdapterContext);
    args.ObjectAttributes = &attrs;
    IDARG_OUT_ADAPTER_INIT out{};
    NTSTATUS status = IddCxAdapterInitAsync(&args, &out);
    if (NT_SUCCESS(status)) AdapterData(out.AdapterObject)->device = DeviceData(device);
    Log("Adapter.Init", status); return status;
}
static NTSTATUS PowerOff(WDFDEVICE device, WDF_POWER_DEVICE_STATE) {
    auto data = DeviceData(device);
    AcquireSRWLockExclusive(&data->lock);
    data->adapter = nullptr; data->count = 0;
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
    const wchar_t* prefix = L"SWD\\REMOTEDISPLAYENUM\\ANYREMOTELAB_REMOTEIDD_V11&SESSIONID_";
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
    wchar_t name[MAX_COMPUTERNAME_LENGTH + 1]; DWORD size = ARRAYSIZE(name);
    if (!GetComputerNameW(name, &size) || wcscmp(name, L"ANYREMOTE-LAB")) return STATUS_ACCESS_DENIED;
    Log("Driver.Entry");
    WDF_DRIVER_CONFIG config; WDF_DRIVER_CONFIG_INIT(&config, AddDevice);
    return WdfDriverCreate(object, path, WDF_NO_OBJECT_ATTRIBUTES, &config, WDF_NO_HANDLE);
}
