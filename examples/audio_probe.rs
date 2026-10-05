//! Scoped WASAPI experiments: process loopback or an explicitly named test device.
#[path = "../src/audio_capture.rs"]
mod audio_capture;
use anyhow::{Context, Result, ensure};
use clap::{Parser, Subcommand};
use serde_json::json;
use std::{
    fs::File,
    io::Write,
    path::PathBuf,
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::{CloseHandle, WAIT_OBJECT_0},
        Media::Audio::*,
        System::{Com::*, Threading::*},
    },
    core::PCWSTR,
};

#[derive(Parser)]
struct Args {
    #[command(subcommand)]
    command: Command,
}
#[derive(Subcommand)]
enum Command {
    Inventory,
    /// Initialize only: report negotiated formats/RAW support without reading samples.
    InspectDevice {
        #[arg(long)]
        endpoint: Option<String>,
        #[arg(long, default_value="communications", value_parser=["communications", "system", "raw"])]
        processing: String,
    },
    Capture {
        #[arg(long)]
        pid: u32,
        #[arg(long, default_value_t = 3)]
        seconds: u32,
        #[arg(long)]
        out: PathBuf,
        #[arg(long)]
        signal_event: Option<String>,
    },
    CaptureDevice {
        #[arg(long)]
        endpoint: String,
        #[arg(long, default_value_t = 3)]
        seconds: u32,
        #[arg(long)]
        out: PathBuf,
        #[arg(long)]
        signal_event: Option<String>,
    },
    Tone {
        #[arg(long, default_value_t = 440.0)]
        frequency: f64,
        #[arg(long, default_value_t = 2)]
        seconds: u32,
        #[arg(long)]
        wait_event: Option<String>,
        #[arg(long)]
        ready_event: Option<String>,
        #[arg(long)]
        finish_event: Option<String>,
    },
}
struct Com;
impl Drop for Com {
    fn drop(&mut self) {
        unsafe {
            CoUninitialize();
        }
    }
}
fn enumerator() -> Result<IMMDeviceEnumerator> {
    Ok(unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_INPROC_SERVER)? })
}
fn inventory() -> Result<serde_json::Value> {
    unsafe {
        let e = enumerator()?;
        let devices = e.EnumAudioEndpoints(eAll, DEVICE_STATE(DEVICE_STATEMASK_ALL))?;
        let mut list = vec![];
        for i in 0..devices.GetCount()? {
            let d = devices.Item(i)?;
            let id = d.GetId()?;
            let text = id.to_string()?;
            CoTaskMemFree(Some(id.0.cast()));
            let direction: IMMEndpoint = windows::core::Interface::cast(&d)?;
            list.push(json!({"id":text,"state":d.GetState()?.0,"capture":direction.GetDataFlow()? == eCapture}));
        }
        let default = e.GetDefaultAudioEndpoint(eRender, eConsole);
        let default_id = default.as_ref().ok().and_then(|d| {
            let id = d.GetId().ok()?;
            let text = id.to_string().ok();
            CoTaskMemFree(Some(id.0.cast()));
            text
        });
        Ok(
            json!({"endpoints":list,"default_render_available":default.is_ok(),
            "default_render_id":default_id,"default_error":default.err().map(|e|format!("{e:?}"))}),
        )
    }
}
fn named_event(name: &str, signal: bool) -> Result<()> {
    let wide: Vec<u16> = name.encode_utf16().chain(Some(0)).collect();
    unsafe {
        let event = OpenEventW(
            if signal {
                EVENT_MODIFY_STATE
            } else {
                SYNCHRONIZATION_SYNCHRONIZE
            },
            false,
            PCWSTR(wide.as_ptr()),
        )?;
        let result = if signal {
            SetEvent(event).map_err(Into::into)
        } else {
            let wait = WaitForSingleObject(event, 120_000);
            if wait == WAIT_OBJECT_0 {
                Ok(())
            } else {
                Err(anyhow::anyhow!("tone start deadline: {wait:?}"))
            }
        };
        let _ = CloseHandle(event);
        result
    }
}
fn capture(
    pid: u32,
    endpoint: Option<&str>,
    seconds: u32,
    out: PathBuf,
    signal: Option<String>,
) -> Result<serde_json::Value> {
    std::fs::create_dir(&out).context("use a fresh capture directory")?;
    let capture = if let Some(id) = endpoint {
        audio_capture::Capture::capture_device(Some(id), audio_capture::Processing::Raw)?
    } else {
        audio_capture::Capture::start(pid)?
    };
    let mut raw = File::create(out.join("audio.s16le"))?;
    let mut packets = File::create(out.join("packets.jsonl"))?;
    let (mut count, mut frames, mut nonzero, mut peak) = (0u64, 0u64, 0u64, 0i32);
    if let Some(name) = signal {
        named_event(&name, true)?;
    }
    let started = Instant::now();
    capture.run(Duration::from_secs(seconds.into()), |p| {
        count += 1; frames += u64::from(p.frames);
        for sample in p.pcm.as_chunks::<2>().0 {
            let x=i16::from_le_bytes([sample[0],sample[1]]) as i32;
            nonzero += u64::from(x!=0); peak=peak.max(x.abs());
        }
        writeln!(packets,"{}",json!({"frames":p.frames,"flags":p.flags,"position":p.device_position,"qpc_100ns":p.qpc_100ns,"received_us":started.elapsed().as_micros()}))?;
        raw.write_all(&p.pcm)?;
        Ok(())
    })?;
    let summary = json!({"pid":pid,"rate":audio_capture::RATE,"channels":audio_capture::CHANNELS,"endpoint_info":capture.endpoint_info,
        "packets":count,"frames":frames,"nonzero_samples":nonzero,"peak_i16":peak,"elapsed_ms":started.elapsed().as_millis()});
    std::fs::write(
        out.join("summary.json"),
        serde_json::to_vec_pretty(&summary)?,
    )?;
    Ok(summary)
}
fn tone(
    frequency: f64,
    seconds: u32,
    gate: Option<String>,
    initialized: Option<String>,
) -> Result<serde_json::Value> {
    ensure!(
        (100.0..=4000.0).contains(&frequency),
        "tone frequency outside test range"
    );
    unsafe {
        let endpoint = enumerator()?
            .GetDefaultAudioEndpoint(eRender, eConsole)
            .context("test tone needs a render endpoint")?;
        let client: IAudioClient = endpoint.Activate(CLSCTX_INPROC_SERVER, None)?;
        client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            AUDCLNT_STREAMFLAGS_EVENTCALLBACK | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
            0,
            0,
            &audio_capture::format(),
            None,
        )?;
        let ready = audio_capture::Event::new()?;
        client.SetEventHandle(ready.handle())?;
        let render: IAudioRenderClient = client.GetService()?;
        let capacity = client.GetBufferSize()?;
        if let Some(name) = initialized {
            named_event(&name, true)?;
        }
        if let Some(name) = gate {
            named_event(&name, false)?;
        }
        let total = u64::from(seconds) * u64::from(audio_capture::RATE);
        let mut sent = 0u64;
        let started = Instant::now();
        client.Start()?;
        let result = (|| -> Result<()> {
            loop {
                let padding = client.GetCurrentPadding()?;
                if sent == total && padding == 0 {
                    break;
                }
                let free = (capacity - padding).min((total - sent) as u32);
                if free > 0 {
                    let data = render.GetBuffer(free)?;
                    let target = std::slice::from_raw_parts_mut(data, free as usize * 4);
                    for frame in target.as_chunks_mut::<4>().0 {
                        // Quiet test signal; no changes to user/device/session volume.
                        let x = (655.0
                            * (sent as f64 * frequency * std::f64::consts::TAU
                                / f64::from(audio_capture::RATE))
                            .sin()) as i16;
                        frame[..2].copy_from_slice(&x.to_le_bytes());
                        frame[2..].copy_from_slice(&x.to_le_bytes());
                        sent += 1;
                    }
                    render.ReleaseBuffer(free, 0)?;
                }
                ensure!(
                    started.elapsed() < Duration::from_secs(u64::from(seconds) + 5),
                    "render deadline"
                );
                ensure!(
                    WaitForSingleObject(ready.handle(), 2000) == WAIT_OBJECT_0,
                    "render event deadline"
                );
            }
            Ok(())
        })();
        let _ = client.Stop();
        result?;
        Ok(
            json!({"pid":std::process::id(),"frames":sent,"frequency":frequency,"elapsed_ms":started.elapsed().as_millis()}),
        )
    }
}
fn main() -> Result<()> {
    let args = Args::parse();
    unsafe {
        CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
    }
    let _com = Com;
    let result = match args.command {
        Command::Inventory => inventory(),
        Command::InspectDevice {
            endpoint,
            processing,
        } => unsafe {
            let devices = enumerator()?;
            let device = if let Some(id) = endpoint {
                let wide: Vec<u16> = id.encode_utf16().chain(Some(0)).collect();
                devices.GetDevice(PCWSTR(wide.as_ptr()))?
            } else {
                devices.GetDefaultAudioEndpoint(eCapture, eCommunications)?
            };
            let processing = match processing.as_str() {
                "communications" => audio_capture::Processing::Communications,
                "system" => audio_capture::Processing::System,
                "raw" => audio_capture::Processing::Raw,
                _ => unreachable!("validated processing option"),
            };
            let (_client, info) = audio_capture::open_endpoint(&device, processing)?;
            Ok(serde_json::to_value(info)?)
        },
        Command::Capture {
            pid,
            seconds,
            out,
            signal_event,
        } => {
            ensure!(
                (1..=30).contains(&seconds),
                "probe duration must be 1..30 seconds"
            );
            capture(pid, None, seconds, out, signal_event)
        }
        Command::CaptureDevice {
            endpoint,
            seconds,
            out,
            signal_event,
        } => {
            ensure!(
                (1..=30).contains(&seconds),
                "probe duration must be 1..30 seconds"
            );
            capture(0, Some(&endpoint), seconds, out, signal_event)
        }
        Command::Tone {
            frequency,
            seconds,
            wait_event,
            ready_event,
            finish_event,
        } => {
            ensure!(
                (1..=10).contains(&seconds),
                "tone duration must be 1..10 seconds"
            );
            let result = tone(frequency, seconds, wait_event, ready_event)?;
            if let Some(name) = finish_event {
                named_event(&name, false)?;
            }
            Ok(result)
        }
    };
    match result {
        Ok(v) => {
            println!("{}", serde_json::to_string_pretty(&v)?);
            Ok(())
        }
        Err(e) => {
            eprintln!("{}", json!({"error":format!("{e:#}")}));
            Err(e)
        }
    }
}
