// AnyRemote console twin display. UMDF 2.25 / IddCx 1.4.
// Coexists with physical console monitors (`IDDCX_ADAPTER_FLAGS_NONE`), starts
// with zero virtual outputs while idle, dynamically arrives/departs 0..8 twin
// monitors matching a connected viewer, and automatically departs all virtual
// monitors when the host's held session lease request cancels or closes.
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
#include <cstdio>
#include <cstring>
#include <new>
#include <initguid.h>

using Microsoft::WRL::ComPtr;

static constexpr UINT MaxMonitors = 8;
static constexpr UINT MinWidth = 320, MaxWidth = 16384;
static constexpr UINT MinHeight = 240, MaxHeight = 16384;
static constexpr UINT MinRefresh = 30, MaxRefresh = 240;

// Private console twin-display control interface. Authenticated users can open
// it, and requests must originate from the active interactive console session.
static const GUID ControlInterface = {
    0x7b4a2e91, 0x3c8f, 0x4d1a, {0x92, 0x6e, 0x54, 0x1b, 0x8a, 0xc3, 0x0f, 0x47}
};

static constexpr ULONG GetMonitorsIoctl =
    CTL_CODE(FILE_DEVICE_UNKNOWN, 0x820, METHOD_BUFFERED, FILE_READ_DATA);
static constexpr ULONG SetMonitorsIoctl =
    CTL_CODE(FILE_DEVICE_UNKNOWN, 0x821, METHOD_BUFFERED, FILE_WRITE_DATA);
static constexpr ULONG HoldSessionIoctl =
    CTL_CODE(FILE_DEVICE_UNKNOWN, 0x822, METHOD_BUFFERED, FILE_WRITE_DATA);

struct ConsoleMonitorSpec {
    UINT Width;
    UINT Height;
    UINT RefreshRate;
};

static bool operator==(const ConsoleMonitorSpec& a, const ConsoleMonitorSpec& b) {
    return a.Width == b.Width && a.Height == b.Height && a.RefreshRate == b.RefreshRate;
}
static bool operator!=(const ConsoleMonitorSpec& a, const ConsoleMonitorSpec& b) {
    return !(a == b);
}

struct ConsoleMonitors {
    UINT Version;
    UINT Count;
    ConsoleMonitorSpec Monitors[MaxMonitors];
};

struct ConsoleMonitorRuntime {
    ConsoleMonitorSpec Spec;
    UINT AdapterLuidLow;
    LONG AdapterLuidHigh;
    UINT TargetId;
};

struct ConsoleMonitorsState {
    UINT Version;
    UINT Count;
    ConsoleMonitorRuntime Monitors[MaxMonitors];
};

static_assert(sizeof(ConsoleMonitorSpec) == 12, "ConsoleMonitorSpec layout");
static_assert(sizeof(ConsoleMonitors) == 8 + MaxMonitors * 12, "ConsoleMonitors layout");
static_assert(sizeof(ConsoleMonitorRuntime) == 24, "ConsoleMonitorRuntime layout");
static_assert(sizeof(ConsoleMonitorsState) == 8 + MaxMonitors * 24, "ConsoleMonitorsState layout");

static bool Valid(const ConsoleMonitors& req) {
    if (req.Version != 1 || req.Count > MaxMonitors) return false;
    for (UINT i = 0; i < req.Count; ++i) {
        const auto& m = req.Monitors[i];
        if (m.Width < MinWidth || m.Width > MaxWidth ||
            m.Height < MinHeight || m.Height > MaxHeight ||
            m.RefreshRate < MinRefresh || m.RefreshRate > MaxRefresh) {
            return false;
        }
    }
    return true;
}

struct DeviceContext {
    SRWLOCK lock;
    IDDCX_ADAPTER adapter;
    IDDCX_MONITOR monitors[MaxMonitors];
    WDFQUEUE leaseQueue;
    UINT count;
    UINT leases;
    ConsoleMonitorsState state;
};
struct AdapterContext { DeviceContext* device; };
WDF_DECLARE_CONTEXT_TYPE_WITH_NAME(DeviceContext, DeviceData);
WDF_DECLARE_CONTEXT_TYPE_WITH_NAME(AdapterContext, AdapterData);

static SRWLOCK LogLock = SRWLOCK_INIT;

static void Log(const char* event, long long value = 0, const void* object = nullptr) {
    if (!TryAcquireSRWLockExclusive(&LogLock)) return;
    wchar_t path[MAX_PATH];
    swprintf_s(path, L"C:\\ProgramData\\AnyRemoteConsoleDisplay\\driver-%lu.jsonl", GetCurrentProcessId());
    HANDLE file = CreateFileW(path, FILE_APPEND_DATA, FILE_SHARE_READ | FILE_SHARE_WRITE,
        nullptr, OPEN_ALWAYS, FILE_ATTRIBUTE_NORMAL, nullptr);
    if (file != INVALID_HANDLE_VALUE) {
        LARGE_INTEGER length{};
        if (GetFileSizeEx(file, &length) && length.QuadPart < 1024 * 1024) {
            char line[280];
            DWORD written;
            int size = sprintf_s(line,
                "{\"event\":\"%s\",\"pid\":%lu,\"tick\":%llu,\"value\":%lld,\"object\":\"%p\"}\n",
                event, GetCurrentProcessId(), GetTickCount64(), value, object);
            if (size > 0) WriteFile(file, line, static_cast<DWORD>(size), &written, nullptr);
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
    Processor(IDDCX_SWAPCHAIN s, HANDLE a, LUID l, DeviceContext* d)
        : swap(s), available(a), luid(l), deviceData(d) {}
    ~Processor() {
        if (stop) SetEvent(stop);
        if (thread) { WaitForSingleObject(thread, INFINITE); CloseHandle(thread); }
        if (stop) CloseHandle(stop);
    }
    bool Start() {
        stop = CreateEventW(nullptr, TRUE, FALSE, nullptr);
        if (!stop) return false;
        thread = CreateThread(nullptr, 0, [](void* p) -> DWORD {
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
        ComPtr<IDXGIDevice> dxgi;
        device.As(&dxgi);
        IDARG_IN_SWAPCHAINSETDEVICE args{};
        args.pDevice = dxgi.Get();
        hr = IddCxSwapChainSetDevice(swap, &args);
        Log("Swapchain.SetDevice", hr);
        if (FAILED(hr)) return;
        UINT frames = 0;
        while (WaitForSingleObject(stop, 0) != WAIT_OBJECT_0) {
            IDARG_OUT_RELEASEANDACQUIREBUFFER buffer{};
            hr = IddCxSwapChainReleaseAndAcquireBuffer(swap, &buffer);
            if (hr == E_PENDING) {
                HANDLE handles[] = { stop, available };
                // Event-driven: OS signals frame availability; no fixed timer.
                if (WaitForMultipleObjects(2, handles, FALSE, INFINITE) == WAIT_OBJECT_0 + 1) continue;
                break;
            }
            if (FAILED(hr)) break;
            ComPtr<IDXGIResource> surface;
            surface.Attach(buffer.MetaData.pSurface);
            ++frames;
            if (frames == 1) Log("Frame.Acquired", frames);
            surface.Reset();
            hr = IddCxSwapChainFinishedProcessingFrame(swap);
            if (FAILED(hr)) break;
        }
        Log("Swapchain.End", hr);
    }
};

struct MonitorContext {
    Processor* processor;
    DeviceContext* device;
    ConsoleMonitorSpec spec;
};
WDF_DECLARE_CONTEXT_TYPE_WITH_NAME(MonitorContext, MonitorData);

static void Signal(DISPLAYCONFIG_VIDEO_SIGNAL_INFO& s, bool monitor, const ConsoleMonitorSpec& spec) {
    s.totalSize = s.activeSize = {spec.Width, spec.Height};
    s.vSyncFreq = {spec.RefreshRate, 1};
    s.hSyncFreq = {spec.RefreshRate * spec.Height, 1};
    s.pixelRate = static_cast<UINT64>(spec.Width) * spec.Height * spec.RefreshRate;
    s.scanLineOrdering = DISPLAYCONFIG_SCANLINE_ORDERING_PROGRESSIVE;
    s.AdditionalSignalInfo.videoStandard = 255;
    s.AdditionalSignalInfo.vSyncFreqDivider = monitor ? 0 : 1;
}

// Build a standards-compliant 128-byte EDID 1.4 block carrying both a standard
// Detailed Timing Descriptor and an exact private descriptor (`'A','R','T','W'`)
// decoded by ParseDescription for arbitrary resolutions up to 16384x16384.
static void BuildEdid(BYTE edid[128], UINT index, const ConsoleMonitorSpec& spec) {
    std::memset(edid, 0, 128);
    // EDID header
    static const BYTE header[8] = {0x00, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x00};
    std::memcpy(edid, header, 8);
    // Manufacturer ID "ANY": A=1, N=14, Y=25 => (1<<10)|(14<<5)|25 = 0x05D9 (big-endian)
    edid[8] = 0x05;
    edid[9] = 0xD9;
    // Product code (LE)
    const UINT16 product = static_cast<UINT16>(0x0100 + index);
    edid[10] = static_cast<BYTE>(product & 0xFF);
    edid[11] = static_cast<BYTE>((product >> 8) & 0xFF);
    // Serial number (LE)
    const UINT32 serial = 0x41520001u + index;
    std::memcpy(&edid[12], &serial, 4);
    // Week 1, Year 2026 (2026 - 1990 = 36)
    edid[16] = 1;
    edid[17] = 36;
    // EDID 1.4
    edid[18] = 1;
    edid[19] = 4;
    // Digital input, 8-bit color, DisplayPort
    edid[20] = 0xA5;
    // Physical size in cm (approx 34x19)
    edid[21] = 34;
    edid[22] = 19;
    // Gamma 2.2
    edid[23] = 0x78;
    // Feature support: RGB 4:4:4, preferred timing in DTD 1, continuous frequency
    edid[24] = 0x07;
    // Standard sRGB chromaticity coordinates
    static const BYTE chroma[10] = {0xEE, 0x91, 0xA3, 0x54, 0x4C, 0x99, 0x26, 0x0F, 0x50, 0x54};
    std::memcpy(&edid[25], chroma, 10);
    // Established timings: none
    edid[35] = edid[36] = edid[37] = 0x00;
    // Standard timings: unused (0x01, 0x01)
    for (int i = 38; i < 54; i += 2) {
        edid[i] = 0x01;
        edid[i + 1] = 0x01;
    }

    // Descriptor 0 (bytes 54..71): Detailed Timing Descriptor (clamped to EDID 12-bit max 4095)
    const UINT dtdW = (spec.Width <= 4095) ? spec.Width : 3840;
    const UINT dtdH = (spec.Height <= 4095) ? spec.Height : 2160;
    const UINT hBlank = 160;
    const UINT vBlank = 40;
    UINT64 pclk10k = (static_cast<UINT64>(dtdW + hBlank) * (dtdH + vBlank) * spec.RefreshRate) / 10000;
    if (pclk10k < 100) pclk10k = 100;
    if (pclk10k > 65535) pclk10k = 65535;
    edid[54] = static_cast<BYTE>(pclk10k & 0xFF);
    edid[55] = static_cast<BYTE>((pclk10k >> 8) & 0xFF);
    edid[56] = static_cast<BYTE>(dtdW & 0xFF);
    edid[57] = static_cast<BYTE>(hBlank & 0xFF);
    edid[58] = static_cast<BYTE>(((dtdW >> 4) & 0xF0) | ((hBlank >> 8) & 0x0F));
    edid[59] = static_cast<BYTE>(dtdH & 0xFF);
    edid[60] = static_cast<BYTE>(vBlank & 0xFF);
    edid[61] = static_cast<BYTE>(((dtdH >> 4) & 0xF0) | ((vBlank >> 8) & 0x0F));
    edid[62] = 48; // H sync offset
    edid[63] = 32; // H sync pulse width
    edid[64] = static_cast<BYTE>((3 << 4) | 6); // V sync offset=3, pulse=6
    edid[65] = 0x00;
    // Physical image size in mm (340 x 190)
    edid[66] = static_cast<BYTE>(340 & 0xFF);
    edid[67] = static_cast<BYTE>(190 & 0xFF);
    edid[68] = static_cast<BYTE>(((340 >> 4) & 0xF0) | ((190 >> 8) & 0x0F));
    edid[69] = 0;
    edid[70] = 0;
    edid[71] = 0x1E; // Digital separate sync, +H/+V

    // Descriptor 1 (bytes 72..89): Monitor Name ("AnyRemote N")
    edid[75] = 0xFC;
    char name[14];
    sprintf_s(name, "AnyRemote %u\n", index + 1);
    const size_t nameLen = std::strlen(name);
    for (size_t i = 0; i < 13; ++i) {
        edid[77 + i] = (i < nameLen) ? static_cast<BYTE>(name[i]) : 0x20;
    }

    // Descriptor 2 (bytes 90..107): Manufacturer-specified private tag 0x0F with exact mode
    edid[93] = 0x0F;
    edid[95] = 'A';
    edid[96] = 'R';
    edid[97] = 'T';
    edid[98] = 'W';
    const UINT16 w16 = static_cast<UINT16>(spec.Width);
    const UINT16 h16 = static_cast<UINT16>(spec.Height);
    const UINT16 r16 = static_cast<UINT16>(spec.RefreshRate);
    std::memcpy(&edid[99], &w16, 2);
    std::memcpy(&edid[101], &h16, 2);
    std::memcpy(&edid[103], &r16, 2);

    // Descriptor 3 (bytes 108..125): Display Range Limits
    edid[111] = 0xFD;
    edid[113] = 30;  // Min V rate Hz
    edid[114] = 240; // Max V rate Hz
    edid[115] = 15;  // Min H rate kHz
    edid[116] = 255; // Max H rate kHz
    edid[117] = 255; // Max pixel clock (2550 MHz)
    edid[118] = 0x00;
    edid[119] = 0x0A;
    for (int i = 120; i < 126; ++i) edid[i] = 0x20;

    // Extension count = 0, checksum byte 127
    edid[126] = 0;
    BYTE sum = 0;
    for (int i = 0; i < 127; ++i) sum = static_cast<BYTE>(sum + edid[i]);
    edid[127] = static_cast<BYTE>(0x100u - sum);
}

static bool DecodeEdidSpec(const IDDCX_MONITOR_DESCRIPTION& desc, ConsoleMonitorSpec& spec) {
    if (desc.Type != IDDCX_MONITOR_DESCRIPTION_TYPE_EDID || desc.DataSize < 128 || !desc.pData) {
        return false;
    }
    const auto* edid = static_cast<const BYTE*>(desc.pData);
    if (edid[93] != 0x0F || edid[95] != 'A' || edid[96] != 'R' || edid[97] != 'T' || edid[98] != 'W') {
        return false;
    }
    UINT16 w = 0, h = 0, r = 0;
    std::memcpy(&w, &edid[99], 2);
    std::memcpy(&h, &edid[101], 2);
    std::memcpy(&r, &edid[103], 2);
    if (w < MinWidth || w > MaxWidth || h < MinHeight || h > MaxHeight || r < MinRefresh || r > MaxRefresh) {
        return false;
    }
    spec = {w, h, r};
    return true;
}

static NTSTATUS ParseDescription(const IDARG_IN_PARSEMONITORDESCRIPTION* in, IDARG_OUT_PARSEMONITORDESCRIPTION* out) {
    ConsoleMonitorSpec spec{};
    if (!DecodeEdidSpec(in->MonitorDescription, spec)) {
        out->MonitorModeBufferOutputCount = 0;
        out->PreferredMonitorModeIdx = NO_PREFERRED_MODE;
        return STATUS_INVALID_PARAMETER;
    }
    out->MonitorModeBufferOutputCount = 1;
    out->PreferredMonitorModeIdx = 0;
    if (in->MonitorModeBufferInputCount > 0 && in->pMonitorModes) {
        auto& m = in->pMonitorModes[0];
        m = {};
        m.Size = sizeof(m);
        m.Origin = IDDCX_MONITOR_MODE_ORIGIN_MONITORDESCRIPTOR;
        Signal(m.MonitorVideoSignalInfo, true, spec);
    }
    return STATUS_SUCCESS;
}

static NTSTATUS DefaultModes(IDDCX_MONITOR monitor, const IDARG_IN_GETDEFAULTDESCRIPTIONMODES* in,
                             IDARG_OUT_GETDEFAULTDESCRIPTIONMODES* out) {
    out->DefaultMonitorModeBufferOutputCount = 1;
    out->PreferredMonitorModeIdx = 0;
    if (in->DefaultMonitorModeBufferInputCount > 0 && in->pDefaultMonitorModes) {
        auto& m = in->pDefaultMonitorModes[0];
        m = {};
        m.Size = sizeof(m);
        m.Origin = IDDCX_MONITOR_MODE_ORIGIN_DRIVER;
        Signal(m.MonitorVideoSignalInfo, true, MonitorData(monitor)->spec);
    }
    return STATUS_SUCCESS;
}

static NTSTATUS TargetModes(IDDCX_MONITOR monitor, const IDARG_IN_QUERYTARGETMODES* in,
                            IDARG_OUT_QUERYTARGETMODES* out) {
    out->TargetModeBufferOutputCount = 1;
    if (in->TargetModeBufferInputCount > 0 && in->pTargetModes) {
        auto& m = in->pTargetModes[0];
        m = {};
        m.Size = sizeof(m);
        Signal(m.TargetVideoSignalInfo.targetVideoSignalInfo, false, MonitorData(monitor)->spec);
    }
    return STATUS_SUCCESS;
}

static NTSTATUS PhysicalSize(IDDCX_MONITOR, IDARG_OUT_MONITORGETPHYSICALSIZE* out) {
    out->PhysicalWidth = 340;
    out->PhysicalHeight = 190;
    return STATUS_SUCCESS;
}

static NTSTATUS Assign(IDDCX_MONITOR monitor, const IDARG_IN_SETSWAPCHAIN* in) {
    Log("Swapchain.Assign");
    auto data = MonitorData(monitor);
    delete data->processor;
    data->processor = nullptr;
    auto p = new (std::nothrow) Processor(in->hSwapChain, in->hNextSurfaceAvailable, in->RenderAdapterLuid, data->device);
    if (!p || !p->Start()) { delete p; return STATUS_INSUFFICIENT_RESOURCES; }
    data->processor = p;
    return STATUS_SUCCESS;
}

static NTSTATUS Unassign(IDDCX_MONITOR monitor) {
    Log("Swapchain.Unassign");
    auto data = MonitorData(monitor);
    delete data->processor;
    data->processor = nullptr;
    return STATUS_SUCCESS;
}

static NTSTATUS Commit(IDDCX_ADAPTER, const IDARG_IN_COMMITMODES* in) {
    Log("Adapter.CommitModes", in->PathCount);
    return STATUS_SUCCESS;
}

static NTSTATUS CreateMonitor(DeviceContext* data, UINT index, const ConsoleMonitorSpec& spec, ConsoleMonitorRuntime& outState) {
    BYTE edid[128];
    BuildEdid(edid, index, spec);

    WDF_OBJECT_ATTRIBUTES attrs;
    WDF_OBJECT_ATTRIBUTES_INIT_CONTEXT_TYPE(&attrs, MonitorContext);
    attrs.EvtCleanupCallback = [](WDFOBJECT obj) {
        delete MonitorData(obj)->processor;
        MonitorData(obj)->processor = nullptr;
    };

    IDDCX_MONITOR_INFO info{};
    info.Size = sizeof(info);
    info.MonitorType = DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INDIRECT_WIRED;
    info.ConnectorIndex = index;
    info.MonitorDescription.Size = sizeof(info.MonitorDescription);
    info.MonitorDescription.Type = IDDCX_MONITOR_DESCRIPTION_TYPE_EDID;
    info.MonitorDescription.DataSize = sizeof(edid);
    info.MonitorDescription.pData = edid;
    // Distinct container GUID family from AnyRemote Remote Display (0x95677547...).
    info.MonitorContainerId = {
        0x84566436 + index, 0xc779, 0x4e2d, {0x83, 0xd2, 0xc0, 0x8a, 0xb3, 0x54, 0x73, 0x94}
    };

    IDARG_IN_MONITORCREATE create{};
    create.ObjectAttributes = &attrs;
    create.pMonitorInfo = &info;
    IDARG_OUT_MONITORCREATE created{};
    NTSTATUS status = IddCxMonitorCreate(data->adapter, &create, &created);
    Log("Monitor.Create", status);
    if (!NT_SUCCESS(status)) return status;

    MonitorData(created.MonitorObject)->device = data;
    MonitorData(created.MonitorObject)->spec = spec;

    IDARG_OUT_MONITORARRIVAL arrival{};
    status = IddCxMonitorArrival(created.MonitorObject, &arrival);
    Log("Monitor.Arrival", status);
    if (!NT_SUCCESS(status)) {
        WdfObjectDelete(created.MonitorObject);
        return status;
    }
    data->monitors[index] = created.MonitorObject;
    outState.Spec = spec;
    outState.AdapterLuidLow = arrival.OsAdapterLuid.LowPart;
    outState.AdapterLuidHigh = arrival.OsAdapterLuid.HighPart;
    outState.TargetId = arrival.OsTargetId;
    return STATUS_SUCCESS;
}

// Caller holds data->lock exclusively.
static void DepartAllMonitors(DeviceContext* data) {
    for (UINT i = 0; i < MaxMonitors; ++i) {
        if (data->monitors[i]) {
            NTSTATUS status = IddCxMonitorDeparture(data->monitors[i]);
            Log("Monitor.Departure", status);
            data->monitors[i] = nullptr;
        }
    }
    data->count = 0;
    data->state = {};
    data->state.Version = 1;
}

// Caller holds data->lock exclusively.
static NTSTATUS ApplyMonitors(DeviceContext* data, const ConsoleMonitors& req) {
    if (!data->adapter) return STATUS_DEVICE_NOT_READY;

    // 1. Depart excess connectors or connectors whose target resolution/refresh changed.
    for (UINT i = 0; i < MaxMonitors; ++i) {
        if (!data->monitors[i]) continue;
        bool keep = i < req.Count && MonitorData(data->monitors[i])->spec == req.Monitors[i];
        if (!keep) {
            NTSTATUS status = IddCxMonitorDeparture(data->monitors[i]);
            Log("Monitor.Departure", status);
            if (!NT_SUCCESS(status)) return status;
            data->monitors[i] = nullptr;
            data->state.Monitors[i] = {};
        }
    }

    // 2. Arrive new or recreated connectors with exact requested target mode.
    for (UINT i = 0; i < req.Count; ++i) {
        if (!data->monitors[i]) {
            ConsoleMonitorRuntime runtime{};
            NTSTATUS status = CreateMonitor(data, i, req.Monitors[i], runtime);
            if (!NT_SUCCESS(status)) {
                DepartAllMonitors(data);
                return status;
            }
            data->state.Monitors[i] = runtime;
        }
    }

    data->count = req.Count;
    data->state.Version = 1;
    data->state.Count = req.Count;
    for (UINT i = req.Count; i < MaxMonitors; ++i) data->state.Monitors[i] = {};
    Log("Monitors.Applied", req.Count);
    return STATUS_SUCCESS;
}

static void OnLeaseCanceled(WDFQUEUE queue, WDFREQUEST request) {
    WdfRequestComplete(request, STATUS_CANCELLED);
    auto data = DeviceData(WdfIoQueueGetDevice(queue));
    AcquireSRWLockExclusive(&data->lock);
    if (data->leases > 0) --data->leases;
    Log("Lease.Canceled", data->leases, request);
    if (data->leases == 0 && data->adapter && data->count > 0) {
        DepartAllMonitors(data);
    }
    ReleaseSRWLockExclusive(&data->lock);
}

static void DeviceControl(WDFDEVICE device, WDFREQUEST request, size_t, size_t length, ULONG code) {
    auto data = DeviceData(device);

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
    const DWORD consoleSession = WTSGetActiveConsoleSessionId();
    if (!NT_SUCCESS(status) || session == 0 || session == MAXDWORD || session != consoleSession) {
        Log("Control.Denied", session);
        WdfRequestComplete(request, NT_SUCCESS(status) ? STATUS_ACCESS_DENIED : status);
        return;
    }

    if (code == GetMonitorsIoctl) {
        ConsoleMonitorsState* out = nullptr;
        status = WdfRequestRetrieveOutputBuffer(
            request, sizeof(ConsoleMonitorsState), reinterpret_cast<void**>(&out), nullptr);
        if (NT_SUCCESS(status)) {
            AcquireSRWLockShared(&data->lock);
            if (!data->adapter) status = STATUS_DEVICE_NOT_READY;
            else *out = data->state;
            ReleaseSRWLockShared(&data->lock);
        }
        WdfRequestCompleteWithInformation(request, status, NT_SUCCESS(status) ? sizeof(ConsoleMonitorsState) : 0);
        return;
    }

    if (code == SetMonitorsIoctl) {
        ConsoleMonitors* in = nullptr;
        status = WdfRequestRetrieveInputBuffer(
            request, sizeof(ConsoleMonitors), reinterpret_cast<void**>(&in), nullptr);
        if (NT_SUCCESS(status)) {
            if (length != sizeof(ConsoleMonitors) || !Valid(*in)) {
                status = STATUS_INVALID_PARAMETER;
            } else {
                AcquireSRWLockExclusive(&data->lock);
                status = ApplyMonitors(data, *in);
                ReleaseSRWLockExclusive(&data->lock);
            }
        }
        Log("Control.SetMonitorsResult", status);
        WdfRequestComplete(request, status);
        return;
    }

    if (code == HoldSessionIoctl) {
        AcquireSRWLockExclusive(&data->lock);
        const bool ready = data->adapter != nullptr && data->leaseQueue != nullptr;
        if (ready) ++data->leases;
        ReleaseSRWLockExclusive(&data->lock);
        if (!ready) {
            WdfRequestComplete(request, STATUS_DEVICE_NOT_READY);
            return;
        }
        // Forward out of the lock so immediate cancellation cannot re-enter data->lock.
        status = WdfRequestForwardToIoQueue(request, data->leaseQueue);
        Log("Lease.ForwardResult", status, request);
        if (!NT_SUCCESS(status)) {
            AcquireSRWLockExclusive(&data->lock);
            if (data->leases > 0) --data->leases;
            if (data->leases == 0 && data->adapter && data->count > 0) {
                DepartAllMonitors(data);
            }
            ReleaseSRWLockExclusive(&data->lock);
            WdfRequestComplete(request, status);
        }
        return;
    }

    WdfRequestComplete(request, STATUS_INVALID_DEVICE_REQUEST);
}

static NTSTATUS AdapterReady(IDDCX_ADAPTER adapter, const IDARG_IN_ADAPTER_INIT_FINISHED* in) {
    Log("Adapter.Ready", in->AdapterInitStatus);
    if (!NT_SUCCESS(in->AdapterInitStatus)) return in->AdapterInitStatus;
    auto data = AdapterData(adapter)->device;
    if (!data) return STATUS_DEVICE_NOT_READY;
    AcquireSRWLockExclusive(&data->lock);
    data->adapter = adapter;
    data->count = 0;
    data->state = {};
    data->state.Version = 1;
    ReleaseSRWLockExclusive(&data->lock);
    // Deliberately arrive zero monitors until a remote client connects.
    return STATUS_SUCCESS;
}

static NTSTATUS PowerOn(WDFDEVICE device, WDF_POWER_DEVICE_STATE) {
    IDDCX_ADAPTER_CAPS caps{};
    caps.Size = sizeof(caps);
    caps.MaxMonitorsSupported = MaxMonitors;
    caps.Flags = IDDCX_ADAPTER_FLAGS_NONE;
    auto& d = caps.EndPointDiagnostics;
    d.Size = sizeof(d);
    d.GammaSupport = IDDCX_FEATURE_IMPLEMENTATION_NONE;
    d.TransmissionType = IDDCX_TRANSMISSION_TYPE_WIRED_OTHER;
    d.pEndPointFriendlyName = L"AnyRemote Console Display";
    d.pEndPointManufacturerName = L"AnyRemote";
    d.pEndPointModelName = L"Console twin virtual display";
    IDDCX_ENDPOINT_VERSION version{};
    version.Size = sizeof(version);
    version.MajorVer = 1;
    d.pFirmwareVersion = d.pHardwareVersion = &version;

    IDARG_IN_ADAPTER_INIT args{};
    args.WdfDevice = device;
    args.pCaps = &caps;
    WDF_OBJECT_ATTRIBUTES attrs;
    WDF_OBJECT_ATTRIBUTES_INIT_CONTEXT_TYPE(&attrs, AdapterContext);
    args.ObjectAttributes = &attrs;
    IDARG_OUT_ADAPTER_INIT out{};
    NTSTATUS status = IddCxAdapterInitAsync(&args, &out);
    Log("Adapter.Init", status, out.AdapterObject);
    if (NT_SUCCESS(status)) {
        if (!out.AdapterObject) return STATUS_UNSUCCESSFUL;
        AdapterData(out.AdapterObject)->device = DeviceData(device);
    }
    return status;
}

static NTSTATUS PowerOff(WDFDEVICE device, WDF_POWER_DEVICE_STATE) {
    auto data = DeviceData(device);
    if (data->leaseQueue) {
        WDFREQUEST req = nullptr;
        while (NT_SUCCESS(WdfIoQueueRetrieveNextRequest(data->leaseQueue, &req))) {
            WdfRequestComplete(req, STATUS_CANCELLED);
        }
    }
    AcquireSRWLockExclusive(&data->lock);
    data->adapter = nullptr;
    data->count = 0;
    data->leases = 0;
    data->state = {};
    for (auto& monitor : data->monitors) monitor = nullptr;
    ReleaseSRWLockExclusive(&data->lock);
    return STATUS_SUCCESS;
}

static NTSTATUS AddDevice(WDFDRIVER, PWDFDEVICE_INIT init) {
    Log("Device.Add");
    WDF_PNPPOWER_EVENT_CALLBACKS power;
    WDF_PNPPOWER_EVENT_CALLBACKS_INIT(&power);
    power.EvtDeviceD0Entry = PowerOn;
    power.EvtDeviceD0Exit = PowerOff;
    WdfDeviceInitSetPnpPowerEventCallbacks(init, &power);

    IDD_CX_CLIENT_CONFIG config;
    IDD_CX_CLIENT_CONFIG_INIT(&config);
    config.EvtIddCxDeviceIoControl = DeviceControl;
    config.EvtIddCxAdapterInitFinished = AdapterReady;
    config.EvtIddCxAdapterCommitModes = Commit;
    config.EvtIddCxParseMonitorDescription = ParseDescription;
    config.EvtIddCxMonitorGetDefaultDescriptionModes = DefaultModes;
    config.EvtIddCxMonitorQueryTargetModes = TargetModes;
    config.EvtIddCxMonitorGetPhysicalSize = PhysicalSize;
    config.EvtIddCxMonitorAssignSwapChain = Assign;
    config.EvtIddCxMonitorUnassignSwapChain = Unassign;
    NTSTATUS status = IddCxDeviceInitConfig(init, &config);
    Log("Device.InitConfig", status);
    if (!NT_SUCCESS(status)) return status;

    WDFDEVICE device;
    WDF_OBJECT_ATTRIBUTES attrs;
    WDF_OBJECT_ATTRIBUTES_INIT_CONTEXT_TYPE(&attrs, DeviceContext);
    status = WdfDeviceCreate(&init, &attrs, &device);
    if (!NT_SUCCESS(status)) return status;

    auto data = DeviceData(device);
    InitializeSRWLock(&data->lock);
    data->state.Version = 1;

    WDF_IO_QUEUE_CONFIG qConfig;
    WDF_IO_QUEUE_CONFIG_INIT(&qConfig, WdfIoQueueDispatchManual);
    qConfig.EvtIoCanceledOnQueue = OnLeaseCanceled;
    qConfig.PowerManaged = WdfFalse;
    status = WdfIoQueueCreate(device, &qConfig, WDF_NO_OBJECT_ATTRIBUTES, &data->leaseQueue);
    Log("Device.LeaseQueue", status);
    if (!NT_SUCCESS(status)) return status;

    status = WdfDeviceCreateDeviceInterface(device, &ControlInterface, nullptr);
    if (NT_SUCCESS(status)) status = IddCxDeviceInitialize(device);
    Log("Device.Initialize", status);
    return status;
}

extern "C" NTSTATUS DriverEntry(PDRIVER_OBJECT object, PUNICODE_STRING path) {
    Log("Driver.Entry");
    WDF_DRIVER_CONFIG config;
    WDF_DRIVER_CONFIG_INIT(&config, AddDevice);
    return WdfDriverCreate(object, path, WDF_NO_OBJECT_ATTRIBUTES, &config, WDF_NO_HANDLE);
}
