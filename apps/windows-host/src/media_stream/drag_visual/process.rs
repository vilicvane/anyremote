//! One native drag window per helper. The system can block a synchronous WGC
//! close when the app destroys its drag window. The display and the next press
//! never inherit that capture session or wait on its native destructor.
use super::{
    DragVisualSpec,
    plane::{CursorEvents, Sampler},
    worker::{Binding, Signal},
};
use crate::{
    capture_child,
    media_ipc::{self, Event},
    native,
};
use anyhow::{Context, Result, ensure};
use anyremote_windows_capture::{Capture, Options, Target};
use anyremote_windows_graphics::{Device, DevicePolicy};
use std::{
    io::{BufRead, Read, Write},
    os::windows::io::AsRawHandle,
    process::Command,
    sync::Arc,
    thread,
};
use windows::Win32::{
    Foundation::{HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT},
    System::Threading::{WaitForMultipleObjects, WaitForSingleObject},
    UI::WindowsAndMessaging::*,
};

pub(super) fn supervise(
    binding: &Arc<Binding>,
    signal: &Signal,
    wake: (u32, u32),
    software: bool,
    current: impl Fn() -> bool,
) -> Result<()> {
    if !current() || binding.spec.bounds().is_none() {
        return Ok(());
    }
    let mut cmd = Command::new(std::env::current_exe()?);
    cmd.arg("--drag-feedback-worker");
    let mut child = capture_child::start(cmd)?;
    let mut input = child.child.stdin.take().context("feedback input")?;
    let mut output = child.child.stdout.take().context("feedback output")?;
    serde_json::to_writer(&mut input, &(binding.spec, software))?;
    input.write_all(b"\n")?;
    input.flush()?;
    let bound = Arc::clone(binding);
    let reader = thread::Builder::new()
        .name("drag-feedback-read".into())
        .spawn(move || {
            while let Ok(Event::Feedback(0, packet)) = media_ipc::read_event(&mut output) {
                if bound.closed()
                    || Some(packet.header.attachment) != bound.spec.detached
                    || packet.header.press != bound.spec.press
                {
                    break;
                }
                *bound.detached.lock().unwrap() = Some(packet);
                native::wake_thread(wake.0, wake.1);
            }
        })?;
    let handle = HANDLE(child.child.as_raw_handle());
    while current() {
        // SAFETY: both owned handles remain open for the duration of this wait.
        let status = unsafe { WaitForMultipleObjects(&[handle, signal.handle()], false, u32::MAX) };
        if status == WAIT_OBJECT_0 {
            break;
        }
        ensure!(
            status.0 == WAIT_OBJECT_0.0 + 1,
            "feedback worker wait failed: {status:?}"
        );
    }
    // EOF belongs to this press alone. Its watcher can exit the helper even
    // if a driver or CaptureService has stopped servicing the sampling thread.
    drop(input);
    // SAFETY: the original Child handle is retained through confirmation.
    match unsafe { WaitForSingleObject(handle, 1000) } {
        WAIT_OBJECT_0 => {
            child.child.wait()?;
        }
        WAIT_TIMEOUT => child.stop()?,
        other => anyhow::bail!("feedback exit wait failed: {other:?}"),
    }
    reader
        .join()
        .map_err(|_| anyhow::anyhow!("feedback pipe reader panicked"))?;
    Ok(())
}

pub(crate) fn feedback_worker() -> Result<()> {
    let mut config = String::new();
    let mut stdin = std::io::stdin().lock();
    (&mut stdin).take(2048).read_line(&mut config)?;
    ensure!(config.ends_with('\n'), "invalid visual request");
    let (spec, software): (DragVisualSpec, bool) = serde_json::from_str(&config)?;
    ensure!(
        spec.detached.is_some_and(|a| a != 0) && spec.press != 0,
        "unbound visual"
    );
    drop(stdin);
    thread::Builder::new()
        .name("drag-feedback-lifetime".into())
        .spawn(|| {
            let _ = std::io::stdin().read(&mut [0]);
            std::process::exit(0);
        })?;
    let _apartment = native::Apartment::new()?;
    let _physical = native::PhysicalPixels::new()?;
    let signal = Arc::new(Signal::new()?);
    let _cursor = CursorEvents::new(signal.clone());
    let device = Device::new(if software {
        DevicePolicy::Warp
    } else {
        DevicePolicy::Hardware
    })?;
    ensure!(spec.bounds().is_some(), "visual retired");
    let arrived = signal.clone();
    let mut capture = Capture::start_with_device(
        device,
        Target::Window(spec.hwnd()),
        Options::default(),
        move || arrived.notify(),
    )?;
    let mut sampler = Sampler::default();
    let mut output = std::io::stdout().lock();
    loop {
        if spec.bounds().is_none() {
            std::process::exit(0)
        }
        let frame = match capture.try_frame() {
            Ok(f) => f,
            Err(_) => std::process::exit(0),
        };
        if let Some(packet) = sampler.sample(spec, frame.as_ref()) {
            media_ipc::write_event(&mut output, &Event::Feedback(0, packet))?;
            output.flush()?;
        }
        // SAFETY: this helper owns both its native message queue and the sampled handle.
        unsafe {
            let mut msg = MSG::default();
            for _ in 0..64 {
                if !PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    break;
                }
                DispatchMessageW(&msg);
            }
            let result = MsgWaitForMultipleObjectsEx(
                Some(&[signal.handle()]),
                u32::MAX,
                QS_ALLINPUT,
                MWMO_INPUTAVAILABLE,
            );
            ensure!(result.0 <= 1, "feedback event wait failed");
        }
    }
}
