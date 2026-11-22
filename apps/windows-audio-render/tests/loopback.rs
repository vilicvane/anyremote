//! Native signal verification in the two isolated product acceptance VMs.
#![cfg(windows)]
use anyhow::{Result, ensure};
use anyremote_windows_audio::{Cancellation, Capture, Processing, Source};
use anyremote_windows_audio_render::{Endpoint, Playback};
use std::{
    num::NonZeroU32,
    ops::ControlFlow,
    sync::{Arc, mpsc},
    thread,
    time::Duration,
};
use windows::{
    Win32::System::SystemInformation::{ComputerNamePhysicalNetBIOS, GetComputerNameExW},
    core::PWSTR,
};

fn lab() -> Result<()> {
    let mut name = [0; 256];
    let mut len = name.len() as u32;
    // SAFETY: Windows writes a native physical machine name into this private buffer.
    unsafe {
        GetComputerNameExW(
            ComputerNamePhysicalNetBIOS,
            Some(PWSTR(name.as_mut_ptr())),
            &mut len,
        )?;
    }
    let name = String::from_utf16(&name[..len as usize])?;
    ensure!(
        ["ANYREMOTE-VIEW2", "ANYREMOTE-UI2"]
            .iter()
            .any(|allowed| name.eq_ignore_ascii_case(allowed)),
        "physical audio fixture requires the dedicated VIEW2 or UI2 VM"
    );
    Ok(())
}

/// Energy projected onto one tone, independent of capture packet phase.
fn tone_ratio(packet: &anyremote_windows_audio::Packet, hz: f64) -> f64 {
    let (mut sine, mut cosine, mut energy) = (0., 0., 0.);
    for (index, frame) in packet.pcm.as_chunks::<4>().0.iter().enumerate() {
        let sample = f64::from(i16::from_le_bytes([frame[0], frame[1]]));
        let phase = std::f64::consts::TAU * index as f64 * hz / 48_000.;
        sine += sample * phase.sin();
        cosine += sample * phase.cos();
        energy += sample * sample;
    }
    let n = f64::from(packet.frames);
    if n < 120. || energy < n * 16. {
        return 0.;
    }
    2. * (sine * sine + cosine * cosine) / (n * energy)
}

#[test]
#[ignore = "emits a synthetic marker to the isolated test VM's own render endpoint"]
fn native_output_is_present_in_the_fixture_process_loopback() -> Result<()> {
    lab()?;
    let (capturing, opened) = mpsc::sync_channel(1);
    let cancel = Cancellation::new()?;
    let stop = cancel.clone();
    let microphone_free_source = Source::ProcessTree(NonZeroU32::new(std::process::id()).unwrap());
    let reader = thread::spawn(move || -> Result<u32> {
        let mut capture = Capture::open(microphone_free_source, Processing::System)?;
        let _ = capturing.send(());
        let mut matched = 0;
        capture.run(&stop, |packet| {
            if tone_ratio(&packet, 1000.) > 0.75 {
                matched += packet.frames;
            }
            ControlFlow::Continue(())
        })?;
        Ok(matched)
    });
    let sink = Arc::new(Playback::new()?);
    let player = sink.clone();
    let (warming, ready) = mpsc::sync_channel(1);
    let writer = thread::spawn(move || {
        player.run(Endpoint::DefaultSpeaker, || {
            let _ = warming.send(());
        })
    });
    let result = (|| -> Result<()> {
        opened.recv_timeout(Duration::from_secs(10))?;
        ready.recv_timeout(Duration::from_secs(10))?;
        let mut marker = Vec::new();
        for frame in 0..480 {
            let sample = ((std::f64::consts::TAU * frame as f64 / 48.).sin() * 2048.) as i16;
            marker.extend_from_slice(&sample.to_le_bytes());
            marker.extend_from_slice(&sample.to_le_bytes());
        }
        for _ in 0..45 {
            sink.push(&marker)?;
            thread::sleep(Duration::from_millis(10));
        }
        Ok(())
    })();
    sink.stop()?;
    cancel.cancel()?;
    let frames = reader.join().expect("capture worker panicked")?;
    writer.join().expect("render worker panicked")?;
    result?;
    ensure!(
        frames >= 4_800,
        "less than 100 ms of the 1 kHz marker in the process loopback ({frames} frames)"
    );
    eprintln!("process loopback confirmed {frames} matching 48 kHz stereo frames");
    Ok(())
}

#[test]
#[ignore = "observes only the isolated VM's purpose-built client process by PID"]
fn authorized_remote_marker_is_audible_and_neighbor_is_silent() -> Result<()> {
    lab()?;
    let origin = std::env::var("ANYREMOTE_AUDIO_TEST_CLIENT_PID")?.parse::<NonZeroU32>()?;
    // Fixed VM-only test program identity. Holding a native process handle
    // pins this lifetime until measurement completes, including during teardown.
    use std::os::windows::io::{FromRawHandle, OwnedHandle};
    use windows::Win32::System::Threading::{
        OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
        QueryFullProcessImageNameW,
    };
    // SAFETY: query only the caller-specified test process on the guarded test VM.
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, origin.get())? };
    // SAFETY: we own the returned handle and keep it alive until after capture.
    let _owner = unsafe { OwnedHandle::from_raw_handle(handle.0) };
    let mut path = [0; 1024];
    let mut length = path.len() as u32;
    // SAFETY: the supplied UTF-16 output buffer and its capacity agree.
    unsafe {
        QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_WIN32,
            PWSTR(path.as_mut_ptr()),
            &mut length,
        )?;
    }
    ensure!(
        String::from_utf16(&path[..length as usize])?
            .eq_ignore_ascii_case(r"C:\RemoteViewLab\AudioClient.exe"),
        "unexpected process loopback target"
    );
    let stop = Cancellation::new()?;
    let finish = stop.clone();
    let mut capture = Capture::open(Source::ProcessTree(origin), Processing::System)?;
    let timer = thread::spawn(move || {
        thread::sleep(Duration::from_secs(4));
        finish.cancel()
    });
    let (mut wanted, mut foreign, mut samples) = (0u32, 0u32, 0u32);
    capture.run(&stop, |packet| {
        samples += packet.frames;
        if tone_ratio(&packet, 1000.) > 0.75 {
            wanted += packet.frames;
        }
        if tone_ratio(&packet, 1700.) > 0.05 {
            foreign += packet.frames;
        }
        ControlFlow::Continue(())
    })?;
    timer.join().unwrap()?;
    eprintln!(
        "client process loopback: total={samples} authorized_1000hz={wanted} ungranted_1700hz={foreign}"
    );
    ensure!(
        wanted >= 4800 && foreign == 0,
        "received output did not isolate the granted source process"
    );
    Ok(())
}
