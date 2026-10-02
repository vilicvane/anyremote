#![windows_subsystem = "windows"]
//! Dedicated VM experiment: keep a software display device alive until an
//! explicit stop event or the one-shot experiment deadline. Installs no driver.
use anyhow::{Context, Result, ensure};
use clap::Parser;
use serde_json::json;
use std::{ffi::c_void, path::PathBuf, sync::mpsc, time::Duration};
use windows::Win32::{
    Devices::Enumeration::Pnp::{
        HSWDEVICE, SW_DEVICE_CREATE_INFO, SWDeviceCapabilitiesDriverRequired,
        SWDeviceCapabilitiesRemovable, SWDeviceCapabilitiesSilentInstall, SwDeviceClose,
        SwDeviceCreate,
    },
    Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT},
    System::Threading::{
        CreateEventW, EVENT_MODIFY_STATE, OpenEventW, SetEvent, WaitForSingleObject,
    },
};
use windows_core::{HRESULT, PCWSTR, w};

#[derive(Parser)]
struct Args {
    #[arg(long)]
    instance: String,
    #[arg(long)]
    out: PathBuf,
    #[arg(long, default_value_t = 1200, value_parser = clap::value_parser!(u32).range(30..=3600))]
    seconds: u32,
    #[arg(long)]
    stop: bool,
}
struct Event(HANDLE);
impl Drop for Event {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}
struct Device(HSWDEVICE);
impl Drop for Device {
    fn drop(&mut self) {
        unsafe {
            SwDeviceClose(self.0);
        }
    }
}
unsafe extern "system" fn created(
    _: HSWDEVICE,
    result: HRESULT,
    context: *const c_void,
    id: PCWSTR,
) {
    let sender = unsafe { &*context.cast::<mpsc::Sender<(HRESULT, String)>>() };
    let id = if id.is_null() {
        String::new()
    } else {
        unsafe { id.to_string().unwrap_or_default() }
    };
    let _ = sender.send((result, id));
}
fn run(a: &Args) -> Result<()> {
    ensure!(
        std::env::var("COMPUTERNAME").as_deref() == Ok("ANYREMOTE-LAB"),
        "dedicated lab VM only"
    );
    ensure!(
        !a.instance.is_empty()
            && a.instance.len() <= 48
            && a.instance
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-'),
        "invalid experiment ID"
    );
    ensure!(!a.out.exists(), "use a new output directory");
    std::fs::create_dir_all(&a.out)?;
    let event_name: Vec<u16> = format!("Global\\AnyRemoteLabVdd-{}\0", a.instance)
        .encode_utf16()
        .collect();
    unsafe {
        if a.stop {
            let event = Event(OpenEventW(
                EVENT_MODIFY_STATE,
                false,
                PCWSTR(event_name.as_ptr()),
            )?);
            SetEvent(event.0)?;
            std::fs::write(
                a.out.join("stop-requested.json"),
                serde_json::to_vec_pretty(&json!({"instance":a.instance,"stop_requested":true}))?,
            )?;
            return Ok(());
        }
        let stop = Event(CreateEventW(
            None,
            true,
            false,
            PCWSTR(event_name.as_ptr()),
        )?);
        let instance: Vec<u16> = a.instance.encode_utf16().chain([0]).collect();
        let info = SW_DEVICE_CREATE_INFO {
            cbSize: std::mem::size_of::<SW_DEVICE_CREATE_INFO>() as u32,
            pszInstanceId: PCWSTR(instance.as_ptr()),
            pszzHardwareIds: w!("MttVDD\0"),
            pszzCompatibleIds: w!("MttVDD\0"),
            CapabilityFlags: (SWDeviceCapabilitiesDriverRequired.0
                | SWDeviceCapabilitiesRemovable.0
                | SWDeviceCapabilitiesSilentInstall.0) as u32,
            pszDeviceDescription: w!("AnyRemote lab virtual display"),
            ..Default::default()
        };
        let (sender, receiver) = mpsc::channel::<(HRESULT, String)>();
        // One callback allocation deliberately lives until process exit, including
        // a late asynchronous completion after a failed creation deadline.
        let callback = Box::into_raw(Box::new(sender));
        let device = Device(SwDeviceCreate(
            w!("AnyRemoteLab"),
            w!("HTREE\\ROOT\\0"),
            &info,
            None,
            Some(created),
            Some(callback.cast()),
        )?);
        let (result, id) = receiver
            .recv_timeout(Duration::from_secs(30))
            .context("device creation deadline")?;
        result.ok().context("software device enumeration")?;
        let ready = json!({"pid":std::process::id(),"instance":a.instance,"device_id":id,"enumerated":true,"driver_started_not_yet_verified":true,"maximum_lifetime_seconds":a.seconds});
        std::fs::write(a.out.join("ready.json"), serde_json::to_vec_pretty(&ready)?)?;
        let wait = WaitForSingleObject(stop.0, a.seconds * 1000);
        ensure!(
            wait == WAIT_OBJECT_0 || wait == WAIT_TIMEOUT,
            "device stop wait failed"
        );
        drop(device);
        std::fs::write(
            a.out.join("closed.json"),
            serde_json::to_vec_pretty(
                &json!({"device_id":id,"close_requested":true,"reason":if wait == WAIT_OBJECT_0 {"explicit_stop"} else {"experiment_deadline"}}),
            )?,
        )?;
    }
    Ok(())
}
fn main() {
    let a = Args::parse();
    if let Err(error) = run(&a) {
        let _ = std::fs::create_dir_all(&a.out);
        let _ = std::fs::write(
            a.out.join("error.json"),
            serde_json::to_vec_pretty(&json!({"error":format!("{error:#}")})).unwrap_or_default(),
        );
        std::process::exit(1);
    }
}
