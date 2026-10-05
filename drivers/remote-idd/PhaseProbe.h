// Opt-in lab experiment, excluded from the normal driver build. Measures whether
// backpressure changes the OS presentation phase rather than just delaying delivery.
static constexpr ULONG PhaseStartIoctl = CTL_CODE(FILE_DEVICE_UNKNOWN, 0x802, METHOD_BUFFERED, FILE_WRITE_DATA);
static constexpr ULONG PhaseReadIoctl = CTL_CODE(FILE_DEVICE_UNKNOWN, 0x803, METHOD_BUFFERED, FILE_WRITE_DATA);
static constexpr UINT PhaseCapacity = 8192;
struct PhaseRequest { UINT Version, Mode, StageMs, Rate; };
struct PhaseRow {
    UINT Frame, Stage;
    UINT64 Acquired, OsPresent, Finished, GateTarget;
    UINT Mode, WaitError;
};
struct PhaseHeader { UINT Version, Count, Dropped, Mode; UINT64 Start, Frequency; UINT StageMs, Rate, DisplayRate, Reserved; };
static_assert(sizeof(PhaseRequest) == 16 && sizeof(PhaseRow) == 48 && sizeof(PhaseHeader) == 48, "Phase probe ABI");
struct PhaseProbeState {
    SRWLOCK lock;
    PhaseHeader header;
    PhaseRow rows[PhaseCapacity];
};
static UINT64 PhaseQpc() { LARGE_INTEGER q; QueryPerformanceCounter(&q); return q.QuadPart; }
static bool PhaseControl(PhaseProbeState& p, WDFREQUEST request, size_t length, ULONG code) {
    if (code != PhaseStartIoctl && code != PhaseReadIoctl) return false;
    NTSTATUS status;
    if (code == PhaseStartIoctl) {
        PhaseRequest* input = nullptr;
        status = WdfRequestRetrieveInputBuffer(request, sizeof(*input), reinterpret_cast<void**>(&input), nullptr);
        if (NT_SUCCESS(status)) {
            if (length != sizeof(*input) || input->Version != 1 || input->Mode > 2 ||
                input->StageMs < 500 || input->StageMs > 5000 || input->Rate < 30 || input->Rate > 240)
                status = STATUS_INVALID_PARAMETER;
            else {
                LARGE_INTEGER frequency; QueryPerformanceFrequency(&frequency);
                AcquireSRWLockExclusive(&p.lock);
                p.header = {1,0,0,input->Mode,PhaseQpc(),static_cast<UINT64>(frequency.QuadPart),input->StageMs,input->Rate,RefreshRate,0};
                ReleaseSRWLockExclusive(&p.lock);
            }
        }
        WdfRequestComplete(request, status);
    } else {
        void* buffer = nullptr; size_t capacity = 0;
        status = WdfRequestRetrieveOutputBuffer(request, sizeof(PhaseHeader)+sizeof(p.rows), &buffer, &capacity);
        size_t bytes = 0;
        if (NT_SUCCESS(status)) {
            AcquireSRWLockShared(&p.lock);
            bytes = sizeof(PhaseHeader) + p.header.Count * sizeof(PhaseRow);
            memcpy(buffer, &p.header, sizeof(p.header));
            memcpy(static_cast<BYTE*>(buffer)+sizeof(p.header), p.rows, p.header.Count*sizeof(PhaseRow));
            ReleaseSRWLockShared(&p.lock);
        }
        WdfRequestCompleteWithInformation(request, status, bytes);
    }
    return true;
}
struct PhaseGate {
    PhaseProbeState* state;
    HANDLE timer = nullptr;
    explicit PhaseGate(PhaseProbeState* p) : state(p) {}
    ~PhaseGate() { if (timer) CloseHandle(timer); }
    PhaseHeader Config() {
        AcquireSRWLockShared(&state->lock);
        auto header = state->header;
        ReleaseSRWLockShared(&state->lock);
        return header;
    }
    static UINT Stage(const PhaseHeader& h, UINT64 now) {
        return h.Mode && now >= h.Start ? static_cast<UINT>((now-h.Start)*1000/h.Frequency/h.StageMs) : 6;
    }
    // Exactly one cancellable high-resolution deadline per experimental gate.
    // Stages: unmodified, phase 0, 1/4, 1/2, 3/4 cycle, unmodified. Automatically
    // expires after six stages even if the controller dies. No idle polling.
    UINT64 Wait(const PhaseHeader& h, UINT mode, HANDLE stop, UINT& error) {
        const auto now = PhaseQpc(); const UINT stage = Stage(h, now);
        if (h.Mode != mode || stage < 1 || stage > 4) return 0;
        if (!timer) timer = CreateWaitableTimerExW(nullptr,nullptr,CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,TIMER_ALL_ACCESS);
        if (!timer) {error = GetLastError(); return 0;}
        const UINT64 phase = h.Frequency * (stage-1) / (4*h.Rate);
        const UINT64 origin = h.Start + phase;
        const UINT64 cycle = (now-origin)*h.Rate/h.Frequency + 1;
        const UINT64 target = origin + cycle*h.Frequency/h.Rate;
        LARGE_INTEGER due; due.QuadPart = -static_cast<LONGLONG>((target-now)*10000000/h.Frequency);
        if (!SetWaitableTimerEx(timer,&due,0,nullptr,nullptr,nullptr,0)) {error=GetLastError();return target;}
        HANDLE handles[] = {stop,timer};
        const DWORD result = WaitForMultipleObjects(2,handles,FALSE,INFINITE);
        if (result != WAIT_OBJECT_0+1) error = result == WAIT_FAILED ? GetLastError() : ERROR_CANCELLED;
        return target;
    }
    void Record(const PhaseHeader& h, UINT frame, UINT64 acquired, UINT64 present, UINT64 finished, UINT64 target, UINT error) {
        const UINT stage = Stage(h,acquired);
        if (stage >= 6) return;
        AcquireSRWLockExclusive(&state->lock);
        if (h.Start == state->header.Start) {
            if (state->header.Count < PhaseCapacity)
                state->rows[state->header.Count++] = {frame,stage,acquired,present,finished,target,h.Mode,error};
            else ++state->header.Dropped;
        }
        ReleaseSRWLockExclusive(&state->lock);
    }
};
