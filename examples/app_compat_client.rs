//! Headless client exercising actual APP hosts; APP-side receipts are verified separately.
#[path = "../src/hyperv_socket.rs"]
mod hyperv_socket;
#[path = "../src/remote_wire.rs"]
mod remote_wire;
use anyhow::{Context, Result, ensure};
use clap::Parser;
use remote_wire::{InputEvent, KeyIdentity, Request, Response, ResponseKind, ViewportSpec};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    fs,
    path::PathBuf,
    time::{Duration, Instant},
};
use windows::Win32::UI::Input::KeyboardAndMouse::{MAPVK_VK_TO_VSC_EX, MapVirtualKeyW};
use windows_core::GUID;

#[derive(Parser)]
struct Args {
    #[arg(long)]
    vm: String,
    #[arg(long)]
    service: String,
    #[arg(long)]
    token_file: PathBuf,
    #[arg(long)]
    pid: u32,
    #[arg(long)]
    hwnd: u64,
    #[arg(long)]
    plan: PathBuf,
    #[arg(long)]
    out: PathBuf,
}
#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Action {
    /// Scripted atomic pair, useful when DOWN itself destroys a popup.
    Tap {
        virtual_key: u16,
    },
    /// Null returns input and snapshots to the selected root window.
    SelectSurface {
        title_contains: Option<String>,
    },
    ExpectSurfaceClosed {
        title_contains: String,
    },
    Click {
        x: f64,
        y: f64,
    },
    PointerBegin {
        button: remote_wire::MouseButton,
        x: f64,
        y: f64,
    },
    PointerButton {
        button: remote_wire::MouseButton,
        down: bool,
    },
    Wheel {
        horizontal: bool,
        delta: i16,
        x: f64,
        y: f64,
    },
    Text {
        value: String,
    },
    Chord {
        keys: Vec<u16>,
    },
    Viewport {
        #[serde(default)]
        window_mode: remote_wire::WindowMode,
        width: u32,
        height: u32,
        dpi: u32,
        #[serde(default)]
        require_dpi: bool,
        #[serde(default)]
        require_size: bool,
    },
    Snapshot {
        name: String,
        #[serde(default)]
        fresh: bool,
    },
    /// Observe an APP-driven resize without sending a viewport that changes it.
    ExpectFrame {
        width: u32,
        height: u32,
        dpi: u32,
    },
    /// Verify rendered APP content, not merely an ACK or a correctly sized blank surface.
    ExpectPixels {
        rect: [f64; 4],
        rgb: [u8; 3],
        tolerance: u8,
        minimum_fraction: f64,
    },
    ExpectWindow {
        mode: remote_wire::WindowMode,
    },
    ExpectCaret {
        rect: [i32; 4],
        tolerance: u32,
    },
    ExpectRejectedChord {
        keys: Vec<u16>,
    },
}
struct Client {
    scene_revision: u64,
    surfaces: Vec<remote_wire::SurfaceInfo>,
    surface_images: std::collections::HashMap<u64, (Response, Vec<u8>)>,
    selected_surface: Option<u64>,
    window: Option<remote_wire::WindowInfo>,
    metadata: Option<Response>,
    socket: hyperv_socket::HyperVStream,
    seq: u64,
    pid: u32,
    hwnd: u64,
    image: Option<(Response, Vec<u8>)>,
    records: Vec<Value>,
    out: PathBuf,
    snapshot_frame: u64,
    last_ack_us: u64,
}
impl Client {
    fn receive(&mut self, deadline: Instant) -> Result<Response> {
        self.socket.set_timeouts(
            deadline
                .checked_duration_since(Instant::now())
                .context("response deadline")?
                .max(Duration::from_millis(1)),
        )?;
        let (r, p) = remote_wire::read_response(&mut self.socket)?;
        ensure!(
            r.source_pid == self.pid && r.source_hwnd == self.hwnd,
            "APP identity changed"
        );
        if r.kind == ResponseKind::Update && r.scene_revision >= self.scene_revision {
            self.scene_revision = r.scene_revision;
            self.surfaces = r.surfaces.clone();
            self.surface_images.retain(|_, (image, _)| {
                self.surfaces
                    .iter()
                    .any(|info| image.surface == Some(info.key) && info.ready)
            });
        }
        if r.surface.is_none() {
            if r.kind == ResponseKind::Update {
                self.metadata = Some(r.clone());
            }
            self.window = r.window.clone();
        }
        if !p.is_empty() {
            let g = r.geometry.as_ref().context("frame lacks geometry")?;
            ensure!(
                !g.pending_frame && r.width == g.physical_width && r.height == g.physical_height,
                "unsettled frame"
            );
            if let Some(key) = r.surface {
                if self
                    .surfaces
                    .iter()
                    .any(|info| info.key == key && info.ready)
                {
                    self.surface_images.insert(key.id, (r.clone(), p));
                }
            } else {
                self.image = Some((r.clone(), p));
            }
        }
        Ok(r)
    }
    fn current_image(&self) -> Option<&(Response, Vec<u8>)> {
        match self.selected_surface {
            Some(id) => self.surface_images.get(&id),
            None => self.image.as_ref(),
        }
    }
    fn command(&mut self, mut events: Vec<InputEvent>, accepted: bool) -> Result<()> {
        if let Some(id) = self.selected_surface {
            let key = self
                .surfaces
                .iter()
                .find(|s| s.key.id == id && s.ready)
                .context("selected surface unavailable")?
                .key;
            for event in &mut events {
                if !matches!(
                    event,
                    InputEvent::KeyboardReset { .. }
                        | InputEvent::Viewport { .. }
                        | InputEvent::CancelPointer
                        | InputEvent::PointerFinish { .. }
                ) {
                    *event = InputEvent::Surface {
                        key,
                        event: Box::new(event.clone()),
                    };
                }
            }
        }
        self.seq += 1;
        remote_wire::write_request(
            &mut self.socket,
            &Request {
                seq: self.seq,
                events: events.clone(),
            },
        )?;
        let end = Instant::now() + Duration::from_secs(10);
        loop {
            let r = self.receive(end)?;
            if r.kind == ResponseKind::Ack {
                let timing = r.host_timing.as_ref().context("ACK lacks host timing")?;
                self.last_ack_us = timing.input_completed_us.unwrap_or(timing.queued_us);
                self.records.push(json!({"request":events,"response":r}));
                ensure!(
                    r.seq == self.seq && r.input_results.len() == events.len(),
                    "ACK identity or length mismatch"
                );
                ensure!(
                    r.input_results.iter().all(|v| v.accepted == accepted),
                    "unexpected input result: {:?}",
                    r.input_results
                );
                return Ok(());
            }
        }
    }
    fn frame(&mut self, predicate: impl Fn(&Response) -> bool) -> Result<()> {
        let end = Instant::now() + Duration::from_secs(10);
        while !self.current_image().is_some_and(|(r, _)| predicate(r)) {
            self.receive(end)?;
        }
        Ok(())
    }
    fn snapshot(&mut self, name: &str, fresh: bool) -> Result<()> {
        ensure!(
            !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'),
            "invalid snapshot name"
        );
        let after = if fresh { self.snapshot_frame } else { 0 };
        let after_us = if fresh { self.last_ack_us } else { 0 };
        self.frame(|r| {
            r.frame_id > after
                && r.host_timing
                    .as_ref()
                    .and_then(|t| t.capture_started_us)
                    .is_some_and(|t| t >= after_us)
        })?;
        let (r, p) = self.current_image().unwrap();
        let mut alpha = [0usize; 3];
        let mut rgba = p.clone();
        for px in rgba.as_chunks_mut::<4>().0 {
            alpha[match px[3] {
                0 => 0,
                255 => 2,
                _ => 1,
            }] += 1;
            px.swap(0, 2);
            // PNG uses straight alpha; WGC and native composition use premultiplied BGRA.
            if px[3] > 0 && px[3] < 255 {
                for i in 0..3 {
                    px[i] = (u32::from(px[i]) * 255 / u32::from(px[3])).min(255) as u8;
                }
            }
        }
        let mut encoder = png::Encoder::new(
            fs::File::create(self.out.join(format!("{name}.png")))?,
            r.width,
            r.height,
        );
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.write_header()?.write_image_data(&rgba)?;
        let record = json!({"image":format!("{name}.png"),"frame":r,"alpha":{"transparent":alpha[0],"partial":alpha[1],"opaque":alpha[2]}});
        self.snapshot_frame = r.frame_id;
        self.records.push(record);
        Ok(())
    }
    fn chord(&mut self, keys: &[u16], accepted: bool) -> Result<()> {
        ensure!(!keys.is_empty() && keys.len() <= 4, "invalid chord length");
        let keys: Vec<_> = keys
            .iter()
            .map(|&vk| {
                let scan = unsafe { MapVirtualKeyW(u32::from(vk), MAPVK_VK_TO_VSC_EX) };
                KeyIdentity {
                    virtual_key: vk,
                    scan_code: (scan & 255) as u16,
                    extended: scan & 0xff00 == 0xe000,
                }
            })
            .collect();
        for (key, down) in keys
            .iter()
            .map(|k| (*k, true))
            .chain(keys.iter().rev().map(|k| (*k, false)))
        {
            self.command(
                vec![InputEvent::KeyEvent {
                    epoch: 1,
                    key,
                    down,
                    repeat: false,
                    repeat_count: 1,
                    system: false,
                }],
                accepted,
            )?;
        }
        Ok(())
    }
    fn run(&mut self, actions: Vec<Action>) -> Result<()> {
        self.snapshot("initial", false)?;
        self.command(vec![InputEvent::KeyboardReset { epoch: 1 }], true)?;
        let mut viewport_generation = 0;
        let mut gesture_id = 0;
        for action in actions {
            match action {
                Action::Tap { virtual_key } => {
                    self.command(vec![InputEvent::Key { virtual_key }], true)?
                }
                Action::SelectSurface { title_contains } => {
                    if let Some(title) = title_contains {
                        let end = Instant::now() + Duration::from_secs(10);
                        loop {
                            if let Some(info) = self.surfaces.iter().find(|s| {
                                s.title.contains(&title)
                                    && s.ready
                                    && self.surface_images.contains_key(&s.key.id)
                            }) {
                                self.selected_surface = Some(info.key.id);
                                self.records.push(json!({"selected_surface":info}));
                                break;
                            }
                            self.receive(end)?;
                        }
                    } else {
                        self.selected_surface = None;
                    }
                }
                Action::ExpectSurfaceClosed { title_contains } => {
                    let end = Instant::now() + Duration::from_secs(10);
                    while self
                        .surfaces
                        .iter()
                        .any(|s| s.title.contains(&title_contains))
                    {
                        self.receive(end)?;
                    }
                    self.records.push(json!({"closed_surface":title_contains,"scene_revision":self.scene_revision}));
                    self.selected_surface = None;
                }
                Action::Click { x, y } => {
                    ensure!(
                        (0.0..1.0).contains(&x) && (0.0..1.0).contains(&y),
                        "click fractions out of range"
                    );
                    let r = &self
                        .current_image()
                        .context("selected surface has no image")?
                        .0;
                    self.command(
                        vec![InputEvent::Click {
                            geometry_generation: r.geometry.as_ref().unwrap().generation,
                            x: (x * f64::from(r.width)) as u32,
                            y: (y * f64::from(r.height)) as u32,
                            width: r.width,
                            height: r.height,
                        }],
                        true,
                    )?;
                }
                Action::PointerBegin { button, x, y } => {
                    ensure!(
                        (0.0..1.0).contains(&x) && (0.0..1.0).contains(&y),
                        "invalid pointer fraction"
                    );
                    let r = &self.current_image().context("missing image")?.0;
                    gesture_id += 1;
                    self.command(
                        vec![InputEvent::PointerBegin {
                            button,
                            gesture_id,
                            x: (x * f64::from(r.width)) as u32,
                            y: (y * f64::from(r.height)) as u32,
                            width: r.width,
                            height: r.height,
                            geometry_generation: r.geometry.as_ref().unwrap().generation,
                        }],
                        true,
                    )?;
                }
                Action::PointerButton { button, down } => {
                    self.command(
                        vec![InputEvent::PointerButton {
                            button,
                            down,
                            gesture_id,
                        }],
                        true,
                    )?;
                }
                Action::Wheel {
                    horizontal,
                    delta,
                    x,
                    y,
                } => {
                    ensure!(
                        (0.0..1.0).contains(&x) && (0.0..1.0).contains(&y),
                        "invalid wheel fraction"
                    );
                    let r = &self.current_image().context("missing image")?.0;
                    self.command(
                        vec![InputEvent::Wheel {
                            horizontal,
                            delta,
                            x: (x * f64::from(r.width)) as u32,
                            y: (y * f64::from(r.height)) as u32,
                            width: r.width,
                            height: r.height,
                            geometry_generation: r.geometry.as_ref().unwrap().generation,
                        }],
                        true,
                    )?;
                }
                Action::Text { value } => {
                    let units: Vec<_> = value.encode_utf16().collect();
                    for batch in units.chunks(remote_wire::MAX_EVENTS) {
                        self.command(
                            batch
                                .iter()
                                .map(|&utf16| InputEvent::Text { utf16 })
                                .collect(),
                            true,
                        )?;
                    }
                }
                Action::Chord { keys } => self.chord(&keys, true)?,
                Action::ExpectRejectedChord { keys } => self.chord(&keys, false)?,
                Action::Snapshot { name, fresh } => self.snapshot(&name, fresh)?,
                Action::ExpectFrame { width, height, dpi } => {
                    self.frame(|r| {
                        r.width == width
                            && r.height == height
                            && r.geometry.as_ref().is_some_and(|g| g.actual_dpi == dpi)
                    })?;
                    self.records.push(json!({
                        "expected_frame": {"width":width,"height":height,"dpi":dpi},
                        "frame":self.image.as_ref().unwrap().0,
                    }));
                }
                Action::ExpectWindow { mode } => {
                    let end = Instant::now() + Duration::from_secs(10);
                    while !self.window.as_ref().is_some_and(|w| w.mode == mode) {
                        self.receive(end)?;
                    }
                    self.records.push(json!({"window":self.window}));
                }
                Action::ExpectCaret { rect, tolerance } => {
                    let end = Instant::now() + Duration::from_secs(10);
                    loop {
                        if let Some(r) = &self.metadata
                            && r.host_timing
                                .as_ref()
                                .is_some_and(|t| t.queued_us >= self.last_ack_us)
                            && let Some(c) = r.caret
                            && [c.x, c.y, c.width as i32, c.height as i32]
                                .iter()
                                .zip(rect)
                                .all(|(actual, expected)| actual.abs_diff(expected) <= tolerance)
                        {
                            self.records.push(json!({"caret_receipt":c,"response":r}));
                            break;
                        }
                        self.receive(end).context("expected caret did not arrive")?;
                    }
                }
                Action::ExpectPixels {
                    rect,
                    rgb,
                    tolerance,
                    minimum_fraction,
                } => {
                    ensure!(
                        rect.iter().all(|v| (0.0..=1.0).contains(v))
                            && rect[0] < rect[2]
                            && rect[1] < rect[3]
                            && (0.0..=1.0).contains(&minimum_fraction),
                        "invalid pixel expectation"
                    );
                    let end = Instant::now() + Duration::from_secs(10);
                    loop {
                        if let Some((r, pixels)) = self.current_image() {
                            let [x0, y0, x1, y1] = [
                                (rect[0] * f64::from(r.width)) as u32,
                                (rect[1] * f64::from(r.height)) as u32,
                                (rect[2] * f64::from(r.width)) as u32,
                                (rect[3] * f64::from(r.height)) as u32,
                            ];
                            let mut matching = 0_u64;
                            for y in y0..y1 {
                                for x in x0..x1 {
                                    let at = ((y * r.width + x) * 4) as usize;
                                    if [pixels[at + 2], pixels[at + 1], pixels[at]]
                                        .iter()
                                        .zip(rgb)
                                        .all(|(actual, expected)| {
                                            actual.abs_diff(expected) <= tolerance
                                        })
                                    {
                                        matching += 1;
                                    }
                                }
                            }
                            let total = u64::from(x1 - x0) * u64::from(y1 - y0);
                            if total > 0 && matching as f64 / total as f64 >= minimum_fraction {
                                self.records.push(json!({"pixel_receipt":{"rect":rect,"rgb":rgb,"matching":matching,"total":total},"frame":r}));
                                break;
                            }
                        }
                        self.receive(end)
                            .context("APP pixels did not reach the expected content")?;
                    }
                }
                Action::Viewport {
                    window_mode,
                    width,
                    height,
                    dpi,
                    require_dpi,
                    require_size,
                } => {
                    viewport_generation += 1;
                    self.command(
                        vec![InputEvent::Viewport {
                            spec: ViewportSpec {
                                window_mode,
                                physical_width: width,
                                physical_height: height,
                                client_dpi: dpi,
                                request_generation: viewport_generation,
                            },
                        }],
                        true,
                    )?;
                    if window_mode != remote_wire::WindowMode::Minimized {
                        self.frame(|r| {
                            r.geometry.as_ref().is_some_and(|g| {
                                g.applied_viewport_request_generation == viewport_generation
                                    && !g.pending_frame
                                    && (!require_dpi || g.actual_dpi == dpi)
                                    && (!require_size
                                        || (g.physical_width == width
                                            && g.physical_height == height))
                            })
                        })?;
                    }
                }
            }
        }
        self.selected_surface = None;
        self.command(vec![InputEvent::KeyboardReset { epoch: 2 }], true)?;
        Ok(())
    }
}
fn main() -> Result<()> {
    let args = Args::parse();
    ensure!(!args.out.exists(), "output already exists");
    fs::create_dir_all(&args.out)?;
    let mut socket = hyperv_socket::HyperVStream::connect(
        GUID::try_from(args.vm.as_str())?,
        GUID::try_from(args.service.as_str())?,
        Duration::from_secs(5),
    )?;
    socket.set_timeouts(Duration::from_secs(10))?;
    remote_wire::write_hello(&mut socket, fs::read_to_string(args.token_file)?.trim())?;
    let mut c = Client {
        scene_revision: 0,
        surfaces: vec![],
        surface_images: Default::default(),
        selected_surface: None,
        window: None,
        metadata: None,
        socket,
        seq: 0,
        pid: args.pid,
        hwnd: args.hwnd,
        image: None,
        records: vec![],
        out: args.out.clone(),
        snapshot_frame: 0,
        last_ack_us: 0,
    };
    let result = c.run(serde_json::from_slice(&fs::read(args.plan)?)?);
    if result.is_err()
        && c.image.is_some()
        && let Err(error) = c.snapshot("failure-last-frame", false)
    {
        c.records
            .push(json!({"failure_snapshot_error":format!("{error:#}")}));
    }
    fs::write(
        args.out.join("report.json"),
        serde_json::to_vec_pretty(
            &json!({"success":result.is_ok(),"error":result.as_ref().err().map(|e|format!("{e:#}")),"source_pid":args.pid,"source_hwnd":args.hwnd,"records":c.records,"app_receipt":"Verify separately using saved files, native window state, or rendered pixels; ACK alone is not receipt."}),
        )?,
    )?;
    result
}
