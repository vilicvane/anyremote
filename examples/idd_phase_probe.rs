//! VM-only experiment for the opt-in ANYREMOTE_PHASE_PROBE driver build.
//! Drives a native animated surface from the compositor clock and records DWM
//! timing independently of the driver's acquisition/completion timestamps.
use anyhow::{Context, Result, ensure};
use clap::Parser;
use serde::Serialize;
use std::{io::Write, mem::size_of, path::PathBuf};
use windows::{
    Win32::{
        Devices::DeviceAndDriverInstallation::*,
        Foundation::*,
        Graphics::{
            Direct3D::*,
            Direct3D11::*,
            DirectComposition::*,
            Dwm::*,
            Dxgi::{Common::*, *},
        },
        Storage::FileSystem::*,
        System::{
            IO::DeviceIoControl, Performance::*, RemoteDesktop::ProcessIdToSessionId,
            Threading::GetCurrentProcessId,
        },
        UI::WindowsAndMessaging::*,
    },
    core::{GUID, Interface, PCWSTR, w},
};

const INTERFACE: GUID = GUID::from_u128(0x6728b82e_105e_4fa7_b694_249dd48bf120);
const START: u32 = (0x22 << 16) | (2 << 14) | (0x802 << 2);
const READ: u32 = (0x22 << 16) | (2 << 14) | (0x803 << 2);
const CAPACITY: usize = 8192;

#[derive(Parser)]
struct Args {
    #[arg(long, value_parser = clap::value_parser!(u32).range(1..=2))]
    mode: u32,
    #[arg(long, default_value_t = 3000, value_parser = clap::value_parser!(u32).range(500..=5000))]
    stage_ms: u32,
    #[arg(long, default_value_t = 60, value_parser = clap::value_parser!(u32).range(30..=240))]
    rate: u32,
    #[arg(long)]
    out: PathBuf,
}

#[repr(C)]
#[derive(Clone, Copy, Default, Serialize)]
struct Header {
    version: u32,
    count: u32,
    dropped: u32,
    mode: u32,
    start: u64,
    frequency: u64,
    stage_ms: u32,
    rate: u32,
    display_rate: u32,
    reserved: u32,
}
#[repr(C)]
#[derive(Clone, Copy, Default, Serialize)]
struct Row {
    frame: u32,
    stage: u32,
    acquired: u64,
    os_present: u64,
    finished: u64,
    gate_target: u64,
    mode: u32,
    wait_error: u32,
}
const _: () = assert!(size_of::<Header>() == 48 && size_of::<Row>() == 48);

struct Device(HANDLE);
impl Drop for Device {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}
fn open_device() -> Result<Device> {
    ensure!(
        std::env::var("COMPUTERNAME").as_deref() == Ok("ANYREMOTE-LAB"),
        "Dedicated lab VM only"
    );
    let mut session = 0;
    unsafe {
        ProcessIdToSessionId(GetCurrentProcessId(), &mut session)?;
    }
    ensure!(session != 0, "Requires interactive lab session");
    let instance: Vec<u16> =
        format!("SWD\\REMOTEDISPLAYENUM\\ANYREMOTELAB_REMOTEIDD_V11&SESSIONID_{session:04X}\0")
            .encode_utf16()
            .collect();
    for _ in 0..3 {
        let mut length = 0;
        let r = unsafe {
            CM_Get_Device_Interface_List_SizeW(
                &mut length,
                &INTERFACE,
                PCWSTR(instance.as_ptr()),
                CM_GET_DEVICE_INTERFACE_LIST_PRESENT,
            )
        };
        ensure!(
            r == CR_SUCCESS && (2..=32768).contains(&length),
            "Remote IDD interface size: {} / {length}",
            r.0
        );
        let mut paths = vec![0u16; length as usize];
        let r = unsafe {
            CM_Get_Device_Interface_ListW(
                &INTERFACE,
                PCWSTR(instance.as_ptr()),
                &mut paths,
                CM_GET_DEVICE_INTERFACE_LIST_PRESENT,
            )
        };
        if r == CR_BUFFER_SMALL {
            continue;
        }
        ensure!(r == CR_SUCCESS, "Remote IDD discovery: {}", r.0);
        let entries: Vec<_> = paths.split(|v| *v == 0).filter(|v| !v.is_empty()).collect();
        ensure!(entries.len() == 1, "Expected one session IDD interface");
        let path: Vec<_> = entries[0].iter().copied().chain(Some(0)).collect();
        return unsafe {
            CreateFileW(
                PCWSTR(path.as_ptr()),
                GENERIC_WRITE.0,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                None,
                OPEN_EXISTING,
                FILE_ATTRIBUTE_NORMAL | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION,
                None,
            )
        }
        .map(Device)
        .context("open experimental IDD");
    }
    anyhow::bail!("Remote IDD discovery raced three times")
}
fn configure(d: &Device, a: &Args, mode: u32) -> Result<()> {
    let input = [1u32, mode, a.stage_ms, a.rate];
    let mut returned = 0;
    unsafe {
        DeviceIoControl(
            d.0,
            START,
            Some(input.as_ptr().cast()),
            size_of_val(&input) as u32,
            None,
            0,
            Some(&mut returned),
            None,
        )
    }
    .context("start phase probe (requires experimental driver)")
}
fn trace(d: &Device) -> Result<(Header, Vec<Row>)> {
    let mut bytes = vec![0u8; size_of::<Header>() + CAPACITY * size_of::<Row>()];
    let mut returned = 0;
    unsafe {
        DeviceIoControl(
            d.0,
            READ,
            None,
            0,
            Some(bytes.as_mut_ptr().cast()),
            bytes.len() as u32,
            Some(&mut returned),
            None,
        )?;
    }
    ensure!(returned as usize >= size_of::<Header>(), "Truncated header");
    let header = unsafe { bytes.as_ptr().cast::<Header>().read_unaligned() };
    ensure!(
        header.version == 1
            && header.count as usize <= CAPACITY
            && returned as usize == size_of::<Header>() + header.count as usize * size_of::<Row>(),
        "Invalid trace ABI"
    );
    let rows = bytes[size_of::<Header>()..returned as usize]
        .as_chunks::<{ size_of::<Row>() }>()
        .0
        .iter()
        .map(|r| unsafe { r.as_ptr().cast::<Row>().read_unaligned() })
        .collect();
    Ok((header, rows))
}
fn qpc() -> Result<u64> {
    let mut q = 0;
    unsafe {
        QueryPerformanceCounter(&mut q)?;
    }
    Ok(q as u64)
}

#[derive(Serialize)]
struct CompositionRow {
    observed: u64,
    vblank: u64,
    refresh_period: u64,
    refresh: u64,
    compose: u64,
}

fn main() -> Result<()> {
    let args = Args::parse();
    let control = open_device()?;
    // Validate output ownership/permissions before changing driver behavior.
    // An empty file is deliberately retained if the experiment fails.
    let mut output = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&args.out)
        .context("reserve a new writable trace output")?;
    unsafe {
        let hwnd = CreateWindowExW(
            WS_EX_NOACTIVATE | WS_EX_NOREDIRECTIONBITMAP,
            w!("STATIC"),
            w!("AnyRemote source refresh phase probe"),
            WS_OVERLAPPEDWINDOW,
            40,
            40,
            720,
            480,
            None,
            None,
            None,
            None,
        )?;
        let mut device = None;
        let mut context = None;
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )?;
        let device = device.unwrap();
        let context = context.unwrap();
        let dxgi: IDXGIDevice = device.cast()?;
        let factory: IDXGIFactory2 = dxgi.GetAdapter()?.GetParent()?;
        let swap = factory.CreateSwapChainForComposition(
            &device,
            &DXGI_SWAP_CHAIN_DESC1 {
                Width: 680,
                Height: 420,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                BufferCount: 2,
                Scaling: DXGI_SCALING_STRETCH,
                SwapEffect: DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
                AlphaMode: DXGI_ALPHA_MODE_PREMULTIPLIED,
                ..Default::default()
            },
            None,
        )?;
        let composition: IDCompositionDevice = DCompositionCreateDevice(&dxgi)?;
        let target = composition.CreateTargetForHwnd(hwnd, true)?;
        let visual = composition.CreateVisual()?;
        visual.SetContent(&swap)?;
        target.SetRoot(&visual)?;
        composition.Commit()?;
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        configure(&control, &args, args.mode)?;
        let result = (|| -> Result<_> {
            let (header, _) = trace(&control)?;
            let end = header.start + header.frequency * args.stage_ms as u64 * 6 / 1000;
            let mut observed = Vec::with_capacity(8192);
            let mut n = 0;
            while qpc()? < end {
                let buffer: ID3D11Texture2D = swap.GetBuffer(0)?;
                let mut view = None;
                device.CreateRenderTargetView(&buffer, None, Some(&mut view))?;
                context
                    .ClearRenderTargetView(view.as_ref().unwrap(), &[0.1, 0.2, (n % 2) as f32, 1.]);
                swap.Present(0, DXGI_PRESENT(0)).ok()?;
                // Wait for a real compositor event, with a watchdog only. No
                // fixed-rate application timer and no per-frame disk output.
                let wait = DCompositionWaitForCompositorClock(None, 1000);
                ensure!(
                    wait != WAIT_FAILED.0 && wait != WAIT_TIMEOUT.0,
                    "Compositor wait failed: {wait}"
                );
                let mut timing = DWM_TIMING_INFO {
                    cbSize: size_of::<DWM_TIMING_INFO>() as u32,
                    ..Default::default()
                };
                DwmGetCompositionTimingInfo(HWND::default(), &mut timing)?;
                observed.push(CompositionRow {
                    observed: qpc()?,
                    vblank: timing.qpcVBlank,
                    refresh_period: timing.qpcRefreshPeriod,
                    refresh: timing.cRefresh,
                    compose: timing.qpcCompose,
                });
                ensure!(observed.len() <= 16384, "Unexpected compositor frequency");
                let mut msg = MSG::default();
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
                n += 1;
            }
            let (header, rows) = trace(&control)?;
            Ok(serde_json::json!({"header":header,"driver":rows,"composition":observed}))
        })();
        // Disable even on an observation failure. The driver also auto-expires.
        let reset = configure(&control, &args, 0);
        let destroy = DestroyWindow(hwnd);
        let data = result?;
        reset?;
        destroy?;
        output.write_all(&serde_json::to_vec(&data)?)?;
        println!("Saved source phase trace: {}", args.out.display());
    }
    Ok(())
}
