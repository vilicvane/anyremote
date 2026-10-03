//! Explicit lab exercise for viewport/DPI geometry and stale-coordinate rejection.
//! It uses the existing text fixture; it does not launch apps or configure monitors.
use anyhow::{Context, Result, ensure};
use clap::Parser;
use serde_json::{Value, json};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};
use windows_core::GUID;
#[path = "../src/hyperv_socket.rs"]
mod hyperv_socket;
#[path = "../src/remote_wire.rs"]
mod remote_wire;
use remote_wire::{InputEvent, Request, Response, ResponseKind, SourceGeometry, ViewportSpec};

#[derive(Parser)]
struct Arguments {
    #[arg(long)]
    vm: String,
    #[arg(long)]
    service: String,
    #[arg(long)]
    token_file: PathBuf,
    #[arg(long)]
    out: PathBuf,
    /// Bind the exercise to the dedicated lab fixture's process and main window.
    #[arg(long)]
    pid: u32,
    #[arg(long)]
    hwnd: u64,
    /// Require a real 192-DPI second display and exercise a cross-monitor move.
    #[arg(long)]
    virtual_display: bool,
    /// Require dynamic DPI updates through the lab remote IDD in one connection.
    #[arg(long, conflicts_with = "virtual_display")]
    remote_display: bool,
}
struct Image {
    response: Response,
    pixels: Vec<u8>,
}
impl Image {
    fn geometry(&self) -> Result<&SourceGeometry> {
        self.response
            .geometry
            .as_ref()
            .context("image lacks geometry")
    }
}
struct Connection {
    stream: hyperv_socket::HyperVStream,
    seq: u64,
    pid: u32,
    hwnd: u64,
    last_image: Option<Arc<Image>>,
    out: PathBuf,
    steps: Vec<Value>,
    require_matching_dpi: bool,
}
impl Connection {
    fn open(args: &Arguments) -> Result<Self> {
        let mut stream = hyperv_socket::HyperVStream::connect(
            GUID::try_from(args.vm.as_str())?,
            GUID::try_from(args.service.as_str())?,
            Duration::from_secs(5),
        )?;
        stream.set_timeouts(Duration::from_secs(8))?;
        remote_wire::write_hello(&mut stream, fs::read_to_string(&args.token_file)?.trim())?;
        Ok(Self {
            stream,
            seq: 0,
            pid: args.pid,
            hwnd: args.hwnd,
            last_image: None,
            out: args.out.clone(),
            steps: vec![],
            require_matching_dpi: args.remote_display,
        })
    }
    fn receive(&mut self, deadline: Instant) -> Result<Arc<Image>> {
        loop {
            let remaining = deadline
                .checked_duration_since(Instant::now())
                .context("viewport probe deadline elapsed")?;
            self.stream
                .set_timeouts(remaining.max(Duration::from_millis(1)))?;
            let (response, pixels) = remote_wire::read_response(&mut self.stream)?;
            if response.surface.is_some() {
                continue;
            }
            ensure!(
                response.source_pid == self.pid && response.source_hwnd == self.hwnd,
                "source identity changed"
            );
            let image = Arc::new(Image { response, pixels });
            if image.response.kind == ResponseKind::Update && image.response.width > 0 {
                let geometry = image.geometry()?;
                ensure!(
                    !geometry.pending_frame
                        && geometry.physical_width == image.response.width
                        && geometry.physical_height == image.response.height,
                    "pixels are not bound to settled geometry"
                );
                self.last_image = Some(image.clone());
            }
            return Ok(image);
        }
    }
    fn command(
        &mut self,
        name: &str,
        events: Vec<InputEvent>,
        accepted: bool,
    ) -> Result<Arc<Image>> {
        self.seq += 1;
        let seq = self.seq;
        remote_wire::write_request(
            &mut self.stream,
            &Request {
                seq,
                events: events.clone(),
            },
        )?;
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            let image = self.receive(deadline)?;
            if image.response.kind == ResponseKind::Ack {
                ensure!(image.response.seq == seq, "unexpected ACK sequence");
                self.steps.push(
                    json!({"name":name,"request_seq":seq,"events":events,"ack":image.response}),
                );
                ensure!(
                    image.response.input_results.len() == events.len(),
                    "wrong ACK length"
                );
                ensure!(
                    image
                        .response
                        .input_results
                        .iter()
                        .all(|ack| ack.accepted == accepted),
                    "unexpected input result: {:?}",
                    image.response.input_results
                );
                return Ok(image);
            }
        }
    }
    fn image(&mut self, name: &str, predicate: impl Fn(&Image) -> bool) -> Result<Arc<Image>> {
        let deadline = Instant::now() + Duration::from_secs(8);
        let image = loop {
            if let Some(image) = self.last_image.as_ref().filter(|image| predicate(image)) {
                break image.clone();
            }
            let response = self.receive(deadline)?;
            ensure!(
                response.response.kind == ResponseKind::Update,
                "unsolicited input ACK"
            );
        };
        let filename = format!("{name}.png");
        save_png(&self.out.join(&filename), &image)?;
        self.steps.push(json!({"name":name,"image":filename,"frame":image.response,"edit_ink_pixels":edit_ink(&image)?}));
        Ok(image)
    }
    fn viewport(
        &mut self,
        generation: u64,
        width: u32,
        height: u32,
        dpi: u32,
        name: &str,
    ) -> Result<Arc<Image>> {
        let before = self
            .last_image
            .as_ref()
            .and_then(|image| image.response.geometry.as_ref())
            .map_or(0, |g| g.generation);
        self.command(
            name,
            vec![InputEvent::Viewport {
                spec: ViewportSpec {
                    window_mode: remote_wire::WindowMode::Normal,
                    physical_width: width,
                    physical_height: height,
                    client_dpi: dpi,
                    request_generation: generation,
                },
            }],
            true,
        )?;
        let require_matching_dpi = self.require_matching_dpi;
        self.image(&format!("{name}-frame"), |image| {
            image.response.geometry.as_ref().is_some_and(|g| {
                !g.pending_frame
                    && g.generation > before
                    && g.applied_viewport_request_generation == generation
                    && (!require_matching_dpi || (g.actual_dpi == dpi && !g.dpi_mismatch))
            })
        })
    }
}
fn save_png(path: &Path, image: &Image) -> Result<()> {
    let mut rgba = image.pixels.clone();
    for pixel in rgba.as_chunks_mut::<4>().0 {
        pixel.swap(0, 2);
        pixel[3] = 255;
    }
    let mut encoder = png::Encoder::new(
        fs::File::create(path)?,
        image.response.width,
        image.response.height,
    );
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.write_header()?.write_image_data(&rgba)?;
    Ok(())
}
fn dip(value: u32, dpi: u32) -> u32 {
    ((u64::from(value) * u64::from(dpi) + 48) / 96) as u32
}
/// The fixture's first EDIT line, excluding this frame's actual caret rectangle.
/// This proves ink appeared/cleared; it does not claim an OCR match for the word.
fn edit_ink(image: &Image) -> Result<u64> {
    let dpi = image.geometry()?.actual_dpi;
    let (left, top, right, bottom) = (dip(24, dpi), dip(79, dpi), dip(210, dpi), dip(105, dpi));
    ensure!(
        right <= image.response.width && bottom <= image.response.height,
        "fixture EDIT region does not fit"
    );
    Ok(count_ink(
        &image.pixels,
        image.response.width,
        [left, top, right, bottom],
        image.response.caret,
    ))
}
fn count_ink(
    pixels: &[u8],
    width: u32,
    rect: [u32; 4],
    caret: Option<remote_wire::CaretRect>,
) -> u64 {
    let [left, top, right, bottom] = rect;
    let mut ink = 0;
    for y in top..bottom {
        for x in left..right {
            // The caret can move when DPI and EDIT margins change. Exclude only
            // its reported physical rectangle, with no padding that hides glyphs.
            if caret.is_some_and(|caret| {
                let px = i64::from(x);
                let py = i64::from(y);
                px >= i64::from(caret.x)
                    && px < i64::from(caret.x) + i64::from(caret.width)
                    && py >= i64::from(caret.y)
                    && py < i64::from(caret.y) + i64::from(caret.height)
            }) {
                continue;
            }
            let offset = (y as usize * width as usize + x as usize) * 4;
            if pixels[offset..offset + 3].iter().all(|v| *v < 96) {
                ink += 1;
            }
        }
    }
    ink
}
fn click(image: &Image, x: u32, y: u32, generation: u64) -> InputEvent {
    InputEvent::Click {
        x,
        y,
        width: image.response.width,
        height: image.response.height,
        geometry_generation: generation,
    }
}
fn run(connection: &mut Connection, virtual_display: bool, remote_display: bool) -> Result<()> {
    let initial = connection.image("initial", |_| true)?;
    connection.command(
        "initial-keyboard-reset",
        vec![InputEvent::KeyboardReset { epoch: 1 }],
        true,
    )?;
    // A background EDIT can leave its last painted caret in the WGC surface
    // while foreground-only caret metadata is absent. Focus without editing,
    // then bind the empty-content check to an image with an actual caret rect.
    let dpi = initial.geometry()?.actual_dpi;
    connection.command(
        "focus-before-empty-check",
        vec![click(
            &initial,
            dip(80, dpi),
            dip(110, dpi),
            initial.geometry()?.generation,
        )],
        true,
    )?;
    let focus_seq = connection.seq;
    let focused = connection.image("focused-initial", |image| {
        image.response.seq >= focus_seq && image.response.caret.is_some()
    })?;
    ensure!(
        edit_ink(&focused)? <= 2,
        "fixture is not empty; refusing to overwrite existing text"
    );
    let first = connection.viewport(1, 600, 360, 96, "viewport-600x360-at-96")?;
    let (second_dpi, second_width, second_height) = if virtual_display {
        (192, 1200, 720)
    } else {
        (144, 900, 540)
    };
    let second = connection.viewport(
        2,
        second_width,
        second_height,
        second_dpi,
        "viewport-high-dpi",
    )?;
    let a = first.geometry()?;
    let b = second.geometry()?;
    if virtual_display || remote_display {
        ensure!(
            a.actual_dpi == 96 && b.actual_dpi == second_dpi && !b.dpi_mismatch,
            "requires a genuine native DPI transition"
        );
        ensure!(
            b.physical_width == second_width && b.physical_height == second_height,
            "native source pixels did not match the high DPI viewport"
        );
    } else {
        ensure!(
            a.actual_dpi == 96 && b.actual_dpi == 96,
            "this lab comparison requires the guest's 96-DPI monitor"
        );
        ensure!(
            a.physical_width == b.physical_width && a.physical_height == b.physical_height,
            "equal-DIP requests produced different remote sizes"
        );
        ensure!(
            b.dpi_mismatch && b.requested_client_dpi == 144,
            "actual/requested DPI mismatch was hidden"
        );
    }
    let small = connection.viewport(3, 32, 32, 96, "viewport-too-small")?;
    ensure!(
        small.geometry()?.constrained,
        "tiny viewport did not report its constraint"
    );
    let (normal_width, normal_height, normal_dpi) = if virtual_display || remote_display {
        (second_width, second_height, second_dpi)
    } else {
        (600, 360, 96)
    };
    let normal = connection.viewport(
        4,
        normal_width,
        normal_height,
        normal_dpi,
        "viewport-normal",
    )?;
    let old_generation = normal.geometry()?.generation;
    let dpi = normal.geometry()?.actual_dpi;
    connection.command(
        "focus-edit",
        vec![click(&normal, dip(80, dpi), dip(110, dpi), old_generation)],
        true,
    )?;
    connection.command(
        "type-viewport",
        "Viewport"
            .encode_utf16()
            .map(|utf16| InputEvent::Text { utf16 })
            .collect(),
        true,
    )?;
    let text_seq = connection.seq;
    connection.image("text-visible", |image| {
        image.response.seq >= text_seq && edit_ink(image).is_ok_and(|ink| ink > 20)
    })?;
    let same = connection.viewport(
        5,
        normal_width,
        normal_height,
        normal_dpi,
        "viewport-same-size-new-generation",
    )?;
    ensure!(
        same.geometry()?.generation > old_generation,
        "same-size request did not advance source generation"
    );
    ensure!(
        same.response.width == normal.response.width
            && same.response.height == normal.response.height,
        "same-size request unexpectedly changed actual client dimensions"
    );
    let clear_x = same.response.width - dip(74, dpi);
    let clear_y = dip(33, dpi);
    connection.command(
        "stale-generation-clear-rejected",
        vec![click(&same, clear_x, clear_y, old_generation)],
        false,
    )?;
    // Rejected input may leave a completely static surface. Explicitly request
    // a fresh capture generation; don't wait for a repaint that need not occur.
    let survived = connection.viewport(
        6,
        normal_width,
        normal_height,
        normal_dpi,
        "text-survived-stale-clear",
    )?;
    ensure!(edit_ink(&survived)? > 20, "stale Clear removed text");
    connection.command(
        "reset-after-rejection",
        vec![InputEvent::KeyboardReset { epoch: 2 }],
        true,
    )?;
    let current = connection.last_image.clone().context("no current image")?;
    connection.command(
        "current-generation-clear",
        vec![click(
            &current,
            clear_x,
            clear_y,
            current.geometry()?.generation,
        )],
        true,
    )?;
    let clear_seq = connection.seq;
    connection.image("clear-confirmed", |image| {
        image.response.seq >= clear_seq && edit_ink(image).is_ok_and(|ink| ink <= 2)
    })?;
    if remote_display {
        for (generation, dpi) in [(7, 192), (8, 96), (9, 192)] {
            let image = connection.viewport(
                generation,
                dip(800, dpi),
                dip(500, dpi),
                dpi,
                &format!("remote-dpi-{generation}-at-{dpi}"),
            )?;
            ensure!(
                image.response.width == dip(800, dpi) && image.response.height == dip(500, dpi),
                "800x500 DIP did not produce the expected native pixels"
            );
            ensure!(
                edit_ink(&image)? <= 2,
                "DPI transition changed cleared content"
            );
        }
    }
    Ok(())
}
fn main() -> Result<()> {
    let args = Arguments::parse();
    fs::create_dir_all(&args.out)?;
    let mut report = json!({"schema_version":1,"kind":"viewport_dpi_geometry_lab_probe","success":false,
        "source_pid":args.pid,"source_hwnd":args.hwnd,"local_ime_exercised":false,
        "pixel_evidence":"Dedicated fixture EDIT ink appeared, survived stale Clear, then cleared; not OCR.",
        "restoration":"Host restores the window placement on disconnect; lab controller verifies actual bounds.","steps":[]});
    let result = (|| -> Result<()> {
        let mut connection = Connection::open(&args)?;
        let result = run(&mut connection, args.virtual_display, args.remote_display);
        report["steps"] = json!(connection.steps);
        result
    })();
    report["success"] = json!(result.is_ok());
    if let Err(error) = &result {
        report["error"] = json!(format!("{error:#}"));
    }
    fs::write(
        args.out.join("viewport-probe.json"),
        serde_json::to_vec_pretty(&report)?,
    )?;
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn moved_caret_is_not_ink_but_adjacent_glyph_is_preserved() {
        let mut pixels = vec![255; 8 * 30 * 4];
        for y in 1..26 {
            pixels[(y * 8 + 3) * 4..(y * 8 + 3) * 4 + 3].fill(0);
        }
        let caret = Some(remote_wire::CaretRect {
            x: 3,
            y: 1,
            width: 1,
            height: 25,
        });
        assert_eq!(count_ink(&pixels, 8, [0, 0, 8, 30], None), 25);
        assert_eq!(count_ink(&pixels, 8, [0, 0, 8, 30], caret), 0);
        pixels[(2 * 8 + 4) * 4..(2 * 8 + 4) * 4 + 3].fill(0);
        assert_eq!(count_ink(&pixels, 8, [0, 0, 8, 30], caret), 1);
    }
}
