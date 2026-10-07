//! Bounded request/response framing for the local VM APP demo.
#![allow(dead_code)]

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::io::{self, Read, Write};

pub use anyremote_probe::frame_limits::{MAX_DIMENSION, MAX_FRAME_BYTES};
pub use anyremote_probe::pointer_model::MouseButton;
pub use anyremote_probe::surface_model::{MAX_SURFACES, SurfaceInfo, SurfaceKey};
pub use anyremote_probe::window_model::{WindowInfo, WindowMode};
pub const MAX_EVENTS: usize = 64;
pub const MAX_PRESSED_KEYS: usize = 256;
pub const MAX_KEY_REPEATS: u16 = 32;
const MAX_JSON_BYTES: usize = 64 * 1024;
const MAX_HELLO_BYTES: usize = 512;
pub const PROTOCOL: &str = "anyremote-app-demo-v31";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Request {
    pub seq: u64,
    pub events: Vec<InputEvent>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum InputEvent {
    Ime {
        operation: anyremote_ime_bridge::model::Operation,
    },
    /// Input bound to a discovered auxiliary window and its displayed geometry.
    /// Nesting, viewport changes and reset events are not permitted inside it.
    Surface {
        key: SurfaceKey,
        event: Box<InputEvent>,
    },
    /// Native window layout request; independent from keyboard epochs. The
    /// client sends it alone after cancelling old input and keeps only latest.
    Viewport {
        spec: ViewportSpec,
    },
    /// A real button transition. The matching up is sent separately, so native
    /// pressed/drag states exist for the duration of the user's gesture.
    PointerBegin {
        button: MouseButton,
        gesture_id: u64,
        geometry_generation: u64,
        x: u32,
        y: u32,
        width: u32,
        height: u32,
    },
    PointerButton {
        gesture_id: u64,
        button: MouseButton,
        down: bool,
    },
    /// Signed wheel deltas are preserved, including partial WHEEL_DELTA units.
    Wheel {
        horizontal: bool,
        delta: i16,
        geometry_generation: u64,
        x: u32,
        y: u32,
        width: u32,
        height: u32,
    },
    /// Release only buttons owned by this connection, if any.
    CancelPointer,
    /// Cumulative physical displacement from this press's fixed remote anchor.
    PointerMotion {
        gesture_id: u64,
        dx: i32,
        dy: i32,
    },
    /// End a press even if its pixels or native window rectangle changed.
    PointerFinish {
        gesture_id: u64,
        cancel: bool,
    },
    /// Latest pointer position in the displayed client image; no button state.
    Move {
        geometry_generation: u64,
        x: u32,
        y: u32,
        width: u32,
        height: u32,
    },
    /// Atomic click convenience for scripted exercises; the GUI uses down/up.
    Click {
        geometry_generation: u64,
        x: u32,
        y: u32,
        width: u32,
        height: u32,
    },
    /// Legacy scripted atomic-key helper. The GUI uses KeyEvent exclusively.
    Key {
        virtual_key: u16,
    },
    /// Raw physical transition. Repeat count comes from the native message;
    /// repeated DOWNs retain one ownership entry. UP requires count=1/repeat=false.
    KeyEvent {
        epoch: u64,
        key: KeyIdentity,
        down: bool,
        repeat: bool,
        repeat_count: u16,
        /// Source WM_SYSKEY classification, retained for diagnostics. SendInput
        /// lets Windows choose the destination message from actual modifier state.
        system: bool,
    },
    /// Release this connection's keys, then acknowledge a strictly newer epoch.
    /// Failed cleanup keeps the old epoch and blocks further keyboard input.
    KeyboardReset {
        epoch: u64,
    },
    Text {
        utf16: u16,
    },
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ViewportSpec {
    pub window_mode: WindowMode,
    pub physical_width: u32,
    pub physical_height: u32,
    pub client_dpi: u32,
    pub request_generation: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SourceGeometry {
    pub generation: u64,
    pub physical_width: u32,
    pub physical_height: u32,
    pub actual_dpi: u32,
    pub applied_viewport_request_generation: u64,
    pub requested_client_dpi: u32,
    pub constrained: bool,
    pub dpi_mismatch: bool,
    /// Native layout was observed, but no surface from its new capture epoch
    /// has passed the geometry checks yet. Old pixels cannot authorize input.
    pub pending_frame: bool,
    pub detail: String,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(deny_unknown_fields)]
pub struct KeyIdentity {
    pub virtual_key: u16,
    /// Set-1 byte, with E0 represented separately. Zero requests VK fallback;
    /// Pause's E1 sequence must use VK_PAUSE with scan_code=0.
    pub scan_code: u16,
    pub extended: bool,
}

impl KeyIdentity {
    /// VK may change with NumLock/layout during a press. A physical scan still
    /// refers to the same held key; scanless fallback uses its virtual key.
    pub fn same_physical_key(self, other: Self) -> bool {
        if self.scan_code != 0 && other.scan_code != 0 {
            self.scan_code == other.scan_code && self.extended == other.extended
        } else {
            self.scan_code == other.scan_code && self.virtual_key == other.virtual_key
        }
    }
}

#[derive(Debug, Default, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct KeyboardState {
    pub epoch: u64,
    pub synchronized: bool,
    /// Owned DOWNs remaining after this response's request sequence. This is
    /// injected ownership, not a claim about physical keyboard state or receipt.
    pub pressed: Vec<KeyIdentity>,
}

pub fn validate_key_identity(key: KeyIdentity) -> io::Result<()> {
    if key.virtual_key == 0
        || key.virtual_key > 0xfe
        || matches!(key.virtual_key, 0x01 | 0x02 | 0x04..=0x06 | 0xe5 | 0xe7)
        || key.scan_code > 0xff
        || (key.virtual_key == 0x13 && key.scan_code != 0)
        || (key.scan_code == 0 && matches!(key.virtual_key, 0x10..=0x12))
    {
        return Err(invalid("Unsupported raw key identity or scan encoding"));
    }
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Response {
    pub ime: Option<anyremote_ime_bridge::model::Context>,
    /// A complete front-to-back roster, with a monotonically increasing revision.
    pub scene_revision: u64,
    pub surfaces: Vec<SurfaceInfo>,
    /// None identifies the main image. Present identifies an independent image.
    pub surface: Option<SurfaceKey>,
    pub window: Option<WindowInfo>,
    pub pointer_state: PointerState,
    pub kind: ResponseKind,
    pub geometry: Option<SourceGeometry>,
    pub seq: u64,
    pub frame_id: u64,
    pub width: u32,
    pub height: u32,
    pub timestamp_100ns: i64,
    pub source_pid: u32,
    pub source_hwnd: u64,
    pub status: String,
    pub input_results: Vec<InputResult>,
    pub keyboard_state: KeyboardState,
    pub host_timing: Option<HostTiming>,
    /// Current guest cursor shape, only when visible over the selected client.
    /// Custom means the cursor has no supported standard shape mapping.
    pub cursor: Option<CursorInfo>,
    /// Accessible native caret bounds in selected-client physical pixels.
    /// None means there is no usable caret; it must not imply exact anchoring.
    pub caret: Option<CaretRect>,
    /// Font at the actual focused insertion range, measured in remote physical
    /// pixels. None means unavailable/mixed/stale; caret height is not a font size.
    pub text_style: Option<TextStyle>,
}

#[derive(Debug, Default, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct PointerState {
    pub gesture_id: u64,
    pub held: bool,
    pub buttons: u8,
    /// HTCAPTION or a sizing hit code, only after a real native loop is observed.
    pub system_hit: Option<i32>,
    /// Actual APP translation since DOWN, in remote physical pixels.
    pub offset: [i32; 2],
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ResponseKind {
    /// Exact Request.seq acknowledgement; keyboard_state is authoritative only
    /// here. Acceptance does not mean the APP processed or painted the input.
    Ack,
    /// Independently pushed image/metadata. seq is latest processed request only
    /// for diagnostics; never reconcile keyboard ownership from an Update.
    Update,
}

/// Microseconds on one server monotonic clock. Never subtract these from a
/// client's clock or from UTC. WGC timestamps have their own QPC representation.
#[derive(Debug, Default, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct HostTiming {
    pub wgc_timestamp_us: Option<i64>,
    pub clock_reply: Option<anyremote_probe::frame_latency::ClockReply>,
    pub capture_stages: Option<anyremote_probe::capture_timing::CaptureTiming>,
    pub request_received_us: Option<u64>,
    pub input_started_us: Option<u64>,
    pub input_completed_us: Option<u64>,
    pub capture_started_us: Option<u64>,
    pub capture_completed_us: Option<u64>,
    pub queued_us: u64,
    pub write_started_us: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct TextStyle {
    pub font_family: String,
    pub em_height_px: f32,
    pub weight: u16,
    pub italic: bool,
    /// Packed 0xRRGGBB; deliberately not the Windows COLORREF byte order.
    pub foreground_rgb: Option<u32>,
    pub background_rgb: Option<u32>,
}

pub fn validate_text_style(style: &TextStyle) -> io::Result<()> {
    if style.font_family.trim().is_empty()
        || style.font_family.len() > 128
        || style.font_family.chars().any(char::is_control)
        || !style.em_height_px.is_finite()
        || !(1.0..=512.0).contains(&style.em_height_px)
        || !(1..=1000).contains(&style.weight)
        || style.foreground_rgb.is_some_and(|rgb| rgb > 0x00ff_ffff)
        || style.background_rgb.is_some_and(|rgb| rgb > 0x00ff_ffff)
    {
        return Err(invalid("Text style contains invalid font units or values"));
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct CursorInfo {
    pub shape: CursorShape,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CursorShape {
    Arrow,
    IBeam,
    Hand,
    SizeAll,
    SizeNs,
    SizeWe,
    SizeNwSe,
    SizeNeSw,
    Wait,
    AppStarting,
    No,
    Custom,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct CaretRect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct InputResult {
    pub accepted: bool,
    pub detail: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Hello {
    protocol: String,
    pub token: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_session: Option<String>,
    #[serde(default)]
    pub microphone: bool,
    #[serde(default)]
    pub passkey: bool,
    #[serde(default)]
    pub exchange: bool,
    #[serde(default)]
    pub video: anyremote_probe::video_wire::Config,
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn write_json<T: Serialize>(writer: &mut impl Write, value: &T, limit: usize) -> io::Result<()> {
    let json = serde_json::to_vec(value).map_err(io::Error::other)?;
    if json.is_empty() || json.len() > limit {
        return Err(invalid("JSON message exceeds its size limit"));
    }
    writer.write_all(&(json.len() as u32).to_le_bytes())?;
    writer.write_all(&json)
}

fn read_json<T: DeserializeOwned>(reader: &mut impl Read, limit: usize) -> io::Result<T> {
    let mut size = [0; 4];
    reader.read_exact(&mut size)?;
    let size = u32::from_le_bytes(size) as usize;
    if size == 0 || size > limit {
        return Err(invalid("JSON message exceeds its size limit"));
    }
    let mut json = vec![0; size];
    reader.read_exact(&mut json)?;
    serde_json::from_slice(&json).map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("Invalid wire JSON: {error}"),
        )
    })
}

fn validate_token(token: &str) -> io::Result<()> {
    if token.is_empty() || token.len() > 128 || !token.is_ascii() {
        return Err(invalid("Session token must contain 1..128 ASCII bytes"));
    }
    Ok(())
}

pub fn write_hello(writer: &mut impl Write, token: &str) -> io::Result<()> {
    write_session_hello(writer, token, None)
}

pub fn write_session_hello(
    writer: &mut impl Write,
    token: &str,
    audio_session: Option<String>,
) -> io::Result<()> {
    write_media_hello(writer, token, audio_session, Default::default())
}

pub fn write_media_hello(
    writer: &mut impl Write,
    token: &str,
    audio_session: Option<String>,
    video: anyremote_probe::video_wire::Config,
) -> io::Result<()> {
    write_channels_hello(writer, token, audio_session, video, false, false)
}

pub fn write_channels_hello(
    writer: &mut impl Write,
    token: &str,
    audio_session: Option<String>,
    video: anyremote_probe::video_wire::Config,
    microphone: bool,
    passkey: bool,
) -> io::Result<()> {
    write_capabilities_hello(
        writer,
        token,
        audio_session,
        video,
        microphone,
        passkey,
        false,
    )
}

pub fn write_capabilities_hello(
    writer: &mut impl Write,
    token: &str,
    audio_session: Option<String>,
    video: anyremote_probe::video_wire::Config,
    microphone: bool,
    passkey: bool,
    exchange: bool,
) -> io::Result<()> {
    video.validate().map_err(io::Error::other)?;
    validate_token(token)?;
    validate_audio_session(audio_session.as_deref())?;
    write_json(
        writer,
        &Hello {
            protocol: PROTOCOL.into(),
            token: token.into(),
            audio_session,
            microphone,
            passkey,
            exchange,
            video,
        },
        MAX_HELLO_BYTES,
    )?;
    writer.flush()
}

pub fn read_hello(reader: &mut impl Read) -> io::Result<String> {
    let hello = read_session_hello(reader)?;
    if hello.audio_session.is_some() {
        return Err(invalid("Audio requires a paired session"));
    }
    Ok(hello.token)
}

// Do not start a device worker until the peer has consumed and authenticated
// its hello. A QUIC RESET can otherwise discard that still-buffered hello when
// optional device initialization fails immediately (for example no speakers).
pub fn write_pairing_ready(writer: &mut impl Write) -> io::Result<()> {
    writer.write_all(b"K")?;
    writer.flush()
}

pub fn read_pairing_ready(reader: &mut impl Read) -> io::Result<()> {
    let mut ready = [0];
    reader.read_exact(&mut ready)?;
    if ready != *b"K" {
        return Err(invalid("Auxiliary channel pairing was not acknowledged"));
    }
    Ok(())
}

fn validate_audio_session(session: Option<&str>) -> io::Result<()> {
    if session.is_some_and(|s| s.len() != 32 || !s.bytes().all(|c| c.is_ascii_hexdigit())) {
        return Err(invalid("Invalid audio session identity"));
    }
    Ok(())
}

pub fn read_session_hello(reader: &mut impl Read) -> io::Result<Hello> {
    let hello: Hello = read_json(reader, MAX_HELLO_BYTES)?;
    if hello.protocol != PROTOCOL {
        return Err(invalid("Unsupported APP demo protocol"));
    }
    validate_token(&hello.token)?;
    validate_audio_session(hello.audio_session.as_deref())?;
    if (hello.microphone || hello.passkey || hello.exchange) && hello.audio_session.is_none() {
        return Err(invalid("Auxiliary channels require a paired session"));
    }
    hello.video.validate().map_err(io::Error::other)?;
    Ok(hello)
}

fn validate_request(request: &Request) -> io::Result<()> {
    if request.events.len() > MAX_EVENTS {
        return Err(invalid("Too many input events"));
    }
    for event in &request.events {
        if let InputEvent::Surface { key, event } = event {
            if key.id == 0
                || key.generation == 0
                || matches!(
                    **event,
                    InputEvent::Surface { .. }
                        | InputEvent::Viewport { .. }
                        | InputEvent::KeyboardReset { .. }
                )
            {
                return Err(invalid("Invalid auxiliary input target or nested event"));
            }
            if let InputEvent::Move {
                geometry_generation,
                ..
            }
            | InputEvent::Click {
                geometry_generation,
                ..
            }
            | InputEvent::PointerBegin {
                geometry_generation,
                ..
            }
            | InputEvent::Wheel {
                geometry_generation,
                ..
            } = **event
                && geometry_generation != key.generation
            {
                return Err(invalid(
                    "Auxiliary input geometry does not match its target",
                ));
            }
            validate_request(&Request {
                seq: request.seq,
                events: vec![(**event).clone()],
            })?;
            continue;
        }
        match event {
            InputEvent::PointerBegin { gesture_id, .. }
            | InputEvent::PointerButton { gesture_id, .. }
            | InputEvent::PointerMotion { gesture_id, .. }
            | InputEvent::PointerFinish { gesture_id, .. }
                if *gesture_id == 0 =>
            {
                return Err(invalid("Pointer gesture identity must be nonzero"));
            }
            InputEvent::PointerMotion { dx, dy, .. }
                if dx.unsigned_abs() > 65536 || dy.unsigned_abs() > 65536 =>
            {
                return Err(invalid(
                    "Pointer displacement exceeds supported desktop bounds",
                ));
            }
            _ => {}
        }
        match event {
            InputEvent::Viewport { spec } => {
                if request.events.len() != 1
                    || spec.request_generation == 0
                    || spec.physical_width == 0
                    || spec.physical_height == 0
                    || spec.physical_width > 16384
                    || spec.physical_height > 16384
                    || !(48..=768).contains(&spec.client_dpi)
                {
                    return Err(invalid("Viewport must be one bounded standalone event"));
                }
            }
            InputEvent::Click {
                x,
                y,
                width,
                height,
                geometry_generation,
            }
            | InputEvent::Move {
                x,
                y,
                width,
                height,
                geometry_generation,
            }
            | InputEvent::PointerBegin {
                x,
                y,
                width,
                height,
                geometry_generation,
                ..
            }
            | InputEvent::Wheel {
                x,
                y,
                width,
                height,
                geometry_generation,
                ..
            } if *geometry_generation == 0
                || *width == 0
                || *height == 0
                || *width > MAX_DIMENSION
                || *height > MAX_DIMENSION
                || x >= width
                || y >= height =>
            {
                return Err(invalid("Click coordinates exceed frame limits"));
            }
            InputEvent::Ime { operation } => operation.validate().map_err(io::Error::other)?,
            InputEvent::Wheel { delta: 0, .. } => return Err(invalid("empty wheel delta")),
            InputEvent::Key { virtual_key } if *virtual_key == 0 || *virtual_key > 255 => {
                return Err(invalid("Virtual key is outside the Windows key range"));
            }
            InputEvent::KeyEvent {
                key,
                down,
                repeat,
                repeat_count,
                ..
            } => {
                validate_key_identity(*key)?;
                if !(1..=MAX_KEY_REPEATS).contains(repeat_count)
                    || (!down && (*repeat || *repeat_count != 1))
                {
                    return Err(invalid("Invalid raw key repeat count or UP flags"));
                }
            }
            _ => {}
        }
    }
    Ok(())
}

pub fn write_request(writer: &mut impl Write, request: &Request) -> io::Result<()> {
    validate_request(request)?;
    write_json(writer, request, MAX_JSON_BYTES)?;
    writer.flush()
}

pub fn read_request(reader: &mut impl Read) -> io::Result<Request> {
    let request = read_json(reader, MAX_JSON_BYTES)?;
    validate_request(&request)?;
    Ok(request)
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FrameAck {
    pub decoded_frame: u64,
    pub client_send_us: u64,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub enum ClientMessage {
    Input(Request),
    FrameAck(FrameAck),
}

pub fn read_client_message(reader: &mut impl Read) -> io::Result<ClientMessage> {
    let message = read_json(reader, MAX_JSON_BYTES)?;
    if let ClientMessage::Input(request) = &message {
        validate_request(request)?;
    }
    Ok(message)
}
pub fn write_frame_ack(
    writer: &mut impl Write,
    decoded_frame: u64,
    client_send_us: u64,
) -> io::Result<()> {
    write_json(
        writer,
        &FrameAck {
            decoded_frame,
            client_send_us,
        },
        MAX_JSON_BYTES,
    )?;
    writer.flush()
}

fn frame_size(response: &Response) -> io::Result<usize> {
    if let Some(context) = &response.ime {
        context.validate().map_err(io::Error::other)?;
    }
    if response.surfaces.len() > MAX_SURFACES {
        return Err(invalid("Too many auxiliary windows"));
    }
    let mut ids = std::collections::HashSet::new();
    for surface in &response.surfaces {
        let width = i64::from(surface.rect[2]) - i64::from(surface.rect[0]);
        let height = i64::from(surface.rect[3]) - i64::from(surface.rect[1]);
        if surface.key.id == 0
            || surface.key.generation == 0
            || !ids.insert(surface.key.id)
            || surface.pid == 0
            || surface.hwnd == 0
            || surface.title.len() > 4096
            || !(1..=i64::from(MAX_DIMENSION)).contains(&width)
            || !(1..=i64::from(MAX_DIMENSION)).contains(&height)
            || surface.rect.iter().any(|v| v.unsigned_abs() > 65536)
            || !(48..=768).contains(&surface.dpi)
        {
            return Err(invalid("Invalid auxiliary window metadata"));
        }
    }
    if let Some(key) = response.surface {
        let surface = response
            .surfaces
            .iter()
            .find(|s| s.key == key)
            .ok_or_else(|| invalid("Image window is absent from roster"))?;
        if response.kind != ResponseKind::Update
            || (response.width > 0
                && (!surface.ready
                    || response.width != (surface.rect[2] - surface.rect[0]) as u32
                    || response.height != (surface.rect[3] - surface.rect[1]) as u32))
        {
            return Err(invalid(
                "Auxiliary image geometry does not match its roster",
            ));
        }
    }
    if response
        .window
        .as_ref()
        .is_some_and(|w| w.title.len() > 4096)
    {
        return Err(invalid("Window title exceeds limit"));
    }
    if response
        .pointer_state
        .system_hit
        .is_some_and(|hit| hit != 2 && !(10..=17).contains(&hit))
        || response
            .pointer_state
            .offset
            .iter()
            .any(|v| v.unsigned_abs() > 65536)
        || (response.pointer_state.held && response.pointer_state.gesture_id == 0)
        || response.pointer_state.buttons & !31 != 0
        || response.pointer_state.held != (response.pointer_state.buttons != 0)
    {
        return Err(invalid("Invalid pointer gesture metadata"));
    }
    if let Some(geometry) = &response.geometry {
        if geometry.generation == 0
            || geometry.physical_width == 0
            || geometry.physical_height == 0
            || geometry.physical_width > 16384
            || geometry.physical_height > 16384
            || !(48..=768).contains(&geometry.actual_dpi)
            || !(48..=768).contains(&geometry.requested_client_dpi)
            || geometry.detail.len() > 1024
        {
            return Err(invalid("Source geometry is outside supported bounds"));
        }
        if response.width != 0
            && (geometry.pending_frame
                || response.width != geometry.physical_width
                || response.height != geometry.physical_height)
        {
            return Err(invalid(
                "Pixel frame does not match its confirmed source geometry",
            ));
        }
    }
    if response.keyboard_state.pressed.len() > MAX_PRESSED_KEYS {
        return Err(invalid("Too many owned keyboard keys"));
    }
    for (i, key) in response.keyboard_state.pressed.iter().enumerate() {
        validate_key_identity(*key)?;
        if response.keyboard_state.pressed[..i]
            .iter()
            .any(|other| key.same_physical_key(*other))
        {
            return Err(invalid(
                "Duplicate physical key in keyboard acknowledgement",
            ));
        }
    }
    if let Some(style) = &response.text_style {
        validate_text_style(style)?;
    }
    if response.width > MAX_DIMENSION || response.height > MAX_DIMENSION {
        return Err(invalid("Frame dimensions exceed the supported limit"));
    }
    if (response.width == 0) != (response.height == 0) {
        return Err(invalid("An empty frame must have both dimensions zero"));
    }
    if response.status.len() > 4096
        || response.input_results.len() > MAX_EVENTS
        || response.input_results.iter().any(|r| r.detail.len() > 1024)
    {
        return Err(invalid("Response metadata exceeds its size limit"));
    }
    if let Some(caret) = response.caret
        && (caret.x < 0
            || caret.y < 0
            || caret.width == 0
            || caret.height == 0
            || i64::from(caret.x) + i64::from(caret.width) > i64::from(MAX_DIMENSION)
            || i64::from(caret.y) + i64::from(caret.height) > i64::from(MAX_DIMENSION))
    {
        return Err(invalid("Caret geometry exceeds client bounds"));
    }
    let bytes = (response.width as usize)
        .checked_mul(response.height as usize)
        .and_then(|pixels| pixels.checked_mul(4))
        .filter(|bytes| *bytes <= MAX_FRAME_BYTES)
        .ok_or_else(|| invalid("Frame byte count exceeds its size limit"))?;
    Ok(bytes)
}

/// A bounded JSON header followed by one independent lossless image block.
pub fn write_response(writer: &mut impl Write, response: &Response, bgra: &[u8]) -> io::Result<()> {
    write_response_measured(writer, response, bgra, true).map(|_| ())
}

pub fn write_response_measured(
    writer: &mut impl Write,
    response: &Response,
    bgra: &[u8],
    compress: bool,
) -> io::Result<anyremote_probe::frame_codec::Stats> {
    if frame_size(response)? != bgra.len() {
        return Err(invalid(
            "BGRA payload length does not match frame dimensions",
        ));
    }
    write_json(writer, response, MAX_JSON_BYTES)?;
    let stats = anyremote_probe::frame_codec::write(writer, bgra, compress)?;
    writer.flush()?;
    Ok(stats)
}

pub fn read_response(reader: &mut impl Read) -> io::Result<(Response, Vec<u8>)> {
    let response = read_json(reader, MAX_JSON_BYTES)?;
    let bgra = anyremote_probe::frame_codec::read(reader, frame_size(&response)?)?;
    Ok((response, bgra))
}

fn video_image(response: &Response) -> anyremote_probe::video_wire::Image {
    anyremote_probe::video_wire::Image {
        width: response.width,
        height: response.height,
        geometry: response.geometry.as_ref().map_or(0, |g| g.generation),
        timestamp: response.timestamp_100ns,
        main: response.surface.is_none(),
    }
}
pub fn write_video_response(
    codec: &mut anyremote_probe::video_wire::Writer,
    writer: &mut impl Write,
    response: &Response,
    bgra: &anyremote_probe::gpu_video::Pixels,
    compress: bool,
) -> anyhow::Result<anyremote_probe::video_wire::Stats> {
    anyhow::ensure!(
        frame_size(response)? == bgra.len(),
        "Invalid video response size"
    );
    write_json(writer, response, MAX_JSON_BYTES)?;
    let stats = codec.write_pixels(writer, video_image(response), bgra, compress)?;
    writer.flush()?;
    Ok(stats)
}
pub fn read_video_response(
    codec: &mut anyremote_probe::video_wire::Reader,
    reader: &mut impl Read,
) -> anyhow::Result<(
    Response,
    anyremote_probe::gpu_video::Pixels,
    anyremote_probe::video_wire::Stats,
)> {
    let (response, pixels, stats, _) = read_video_response_timed(codec, reader)?;
    Ok((response, pixels, stats))
}
pub fn read_video_response_timed(
    codec: &mut anyremote_probe::video_wire::Reader,
    reader: &mut impl Read,
) -> anyhow::Result<(
    Response,
    anyremote_probe::gpu_video::Pixels,
    anyremote_probe::video_wire::Stats,
    std::time::Instant,
)> {
    let response: Response = read_json(reader, MAX_JSON_BYTES)?;
    let header_received = std::time::Instant::now();
    frame_size(&response)?;
    let (pixels, stats) = codec.read_pixels(reader, video_image(&response))?;
    Ok((response, pixels, stats, header_received))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    #[test]
    fn frame_credit_and_keyboard_messages_preserve_boundaries() {
        let request = Request {
            seq: 7,
            events: vec![InputEvent::Key { virtual_key: 65 }],
        };
        let mut wire = Vec::new();
        write_request(&mut wire, &request).unwrap();
        write_frame_ack(&mut wire, 100, 1234).unwrap();
        write_request(&mut wire, &request).unwrap();
        let mut reader = Cursor::new(wire);
        assert!(
            matches!(read_client_message(&mut reader).unwrap(), ClientMessage::Input(r) if r == request)
        );
        assert!(matches!(
            read_client_message(&mut reader).unwrap(),
            ClientMessage::FrameAck(FrameAck {
                decoded_frame: 100,
                client_send_us: 1234
            })
        ));
        assert!(
            matches!(read_client_message(&mut reader).unwrap(), ClientMessage::Input(r) if r == request)
        );
        assert_eq!(reader.position(), reader.get_ref().len() as u64);
        let mut invalid = Vec::new();
        write_json(
            &mut invalid,
            &serde_json::json!({"decoded_frame":100,"events":[]}),
            MAX_JSON_BYTES,
        )
        .unwrap();
        assert!(read_client_message(&mut Cursor::new(invalid)).is_err());
    }
    #[test]
    fn auxiliary_input_rejects_missing_identity_nested_targets_and_viewport_mutation() {
        let key = SurfaceKey {
            id: 1,
            generation: 2,
        };
        let event = InputEvent::Move {
            geometry_generation: 2,
            x: 0,
            y: 0,
            width: 1,
            height: 1,
        };
        let request = |key, event| Request {
            seq: 1,
            events: vec![InputEvent::Surface {
                key,
                event: Box::new(event),
            }],
        };
        let valid = request(key, event.clone());
        let mut bytes = vec![];
        write_request(&mut bytes, &valid).unwrap();
        assert_eq!(read_request(&mut Cursor::new(bytes)).unwrap(), valid);
        assert!(
            write_request(
                &mut vec![],
                &request(SurfaceKey { id: 0, ..key }, event.clone())
            )
            .is_err()
        );
        assert!(
            write_request(
                &mut vec![],
                &request(
                    key,
                    InputEvent::Surface {
                        key,
                        event: Box::new(event)
                    }
                )
            )
            .is_err()
        );
        assert!(
            write_request(
                &mut vec![],
                &request(key, InputEvent::KeyboardReset { epoch: 1 })
            )
            .is_err()
        );
        let mut orphan = response();
        orphan.surface = Some(key);
        assert!(write_response(&mut vec![], &orphan, &[0; 8]).is_err());
    }

    fn response() -> Response {
        Response {
            ime: None,
            scene_revision: 0,
            surfaces: vec![],
            surface: None,
            window: None,
            pointer_state: Default::default(),
            kind: ResponseKind::Update,
            geometry: None,
            seq: 4,
            frame_id: 9,
            width: 2,
            height: 1,
            timestamp_100ns: 12345,
            source_pid: 7,
            source_hwnd: 10,
            status: "ready".into(),
            input_results: vec![InputResult {
                accepted: true,
                detail: "click sent".into(),
            }],
            cursor: Some(CursorInfo {
                shape: CursorShape::IBeam,
            }),
            caret: Some(CaretRect {
                x: 1,
                y: 0,
                width: 1,
                height: 1,
            }),
            text_style: None,
            keyboard_state: KeyboardState::default(),
            host_timing: None,
        }
    }

    #[test]
    fn request_response_and_next_frame_preserve_boundaries() {
        let request = Request {
            seq: 4,
            events: vec![
                InputEvent::Click {
                    geometry_generation: 1,
                    x: 1,
                    y: 0,
                    width: 2,
                    height: 1,
                },
                InputEvent::Key { virtual_key: 65 },
                InputEvent::Text { utf16: 0x4e2d },
            ],
        };
        let frame = response();
        let pixels = [0, 1, 2, 255, 3, 4, 5, 255];
        let mut wire = Vec::new();
        write_hello(&mut wire, "test-session-token").unwrap();
        write_request(&mut wire, &request).unwrap();
        write_response(&mut wire, &frame, &pixels).unwrap();
        write_request(&mut wire, &request).unwrap();
        let mut cursor = Cursor::new(wire);
        assert_eq!(read_hello(&mut cursor).unwrap(), "test-session-token");
        assert_eq!(read_request(&mut cursor).unwrap(), request);
        assert_eq!(
            read_response(&mut cursor).unwrap(),
            (frame, pixels.to_vec())
        );
        assert_eq!(read_request(&mut cursor).unwrap(), request);
        assert_eq!(cursor.position(), cursor.get_ref().len() as u64);
    }

    #[test]
    fn rejects_large_prefix_before_reading_payload() {
        for size in [0, (MAX_JSON_BYTES + 1) as u32, u32::MAX] {
            assert_eq!(
                read_request(&mut Cursor::new(size.to_le_bytes()))
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::InvalidData
            );
        }
    }

    #[test]
    fn rejects_untrusted_frame_dimensions_before_allocation() {
        for (width, height) in [(4097, 1), (1, 4097), (1, 0), (u32::MAX, u32::MAX)] {
            let frame = Response {
                ime: None,
                scene_revision: 0,
                surfaces: vec![],
                surface: None,
                width,
                height,
                ..response()
            };
            let mut wire = Vec::new();
            write_json(&mut wire, &frame, MAX_JSON_BYTES).unwrap();
            assert_eq!(
                read_response(&mut Cursor::new(wire)).unwrap_err().kind(),
                io::ErrorKind::InvalidData
            );
        }
    }

    #[test]
    fn maximized_4k_frame_and_far_edge_input_preserve_wire_boundaries() {
        let frame = Response {
            ime: None,
            scene_revision: 0,
            surfaces: vec![],
            surface: None,
            width: 3840,
            height: 2160,
            caret: Some(CaretRect {
                x: 3800,
                y: 2100,
                width: 2,
                height: 32,
            }),
            ..response()
        };
        let mut pixels = vec![0; 3840 * 2160 * 4];
        pixels[0] = 17;
        *pixels.last_mut().unwrap() = 231;
        let mut wire = Vec::new();
        write_response(&mut wire, &frame, &pixels).unwrap();
        write_response(&mut wire, &response(), &[3; 8]).unwrap();
        let mut reader = Cursor::new(wire);
        let (decoded, payload) = read_response(&mut reader).unwrap();
        assert_eq!(decoded, frame);
        assert_eq!(payload, pixels);
        assert_eq!(read_response(&mut reader).unwrap().1, [3; 8]);
        let request = Request {
            seq: 1,
            events: vec![InputEvent::Click {
                geometry_generation: 1,
                x: 3839,
                y: 2159,
                width: 3840,
                height: 2160,
            }],
        };
        let mut wire = Vec::new();
        write_request(&mut wire, &request).unwrap();
        assert_eq!(read_request(&mut Cursor::new(wire)).unwrap(), request);
    }

    #[test]
    fn rejects_event_flood_and_unknown_message_fields() {
        let request = Request {
            seq: 1,
            events: vec![InputEvent::Key { virtual_key: 65 }; MAX_EVENTS + 1],
        };
        let mut wire = Vec::new();
        write_json(&mut wire, &request, MAX_JSON_BYTES).unwrap();
        assert!(read_request(&mut Cursor::new(wire)).is_err());
        let mut wire = Vec::new();
        write_json(
            &mut wire,
            &serde_json::json!({"seq":1,"events":[],"command":"exec"}),
            MAX_JSON_BYTES,
        )
        .unwrap();
        assert!(read_request(&mut Cursor::new(wire)).is_err());
    }

    #[test]
    fn truncated_frame_is_not_treated_as_complete() {
        let mut wire = Vec::new();
        write_json(&mut wire, &response(), MAX_JSON_BYTES).unwrap();
        wire.extend_from_slice(&[1, 2, 3]);
        assert_eq!(
            read_response(&mut Cursor::new(wire)).unwrap_err().kind(),
            io::ErrorKind::UnexpectedEof
        );
    }

    #[test]
    fn zero_frame_is_valid_but_mismatched_payload_is_not() {
        let empty = Response {
            ime: None,
            scene_revision: 0,
            surfaces: vec![],
            surface: None,
            width: 0,
            height: 0,
            status: "waiting for capture".into(),
            ..response()
        };
        let mut wire = Vec::new();
        write_response(&mut wire, &empty, &[]).unwrap();
        assert_eq!(
            read_response(&mut Cursor::new(wire)).unwrap(),
            (empty, vec![])
        );
        let mut wire = Vec::new();
        assert!(write_response(&mut wire, &response(), &[0; 7]).is_err());
        assert!(wire.is_empty());
    }

    #[test]
    fn hello_rejects_bad_version_and_oversized_token() {
        let mut wire = Vec::new();
        write_json(
            &mut wire,
            &Hello {
                protocol: "other".into(),
                token: "a".into(),
                audio_session: None,
                microphone: false,
                passkey: false,
                exchange: false,
                video: Default::default(),
            },
            MAX_HELLO_BYTES,
        )
        .unwrap();
        assert!(read_hello(&mut Cursor::new(wire)).is_err());
        assert!(write_hello(&mut Vec::new(), &"x".repeat(129)).is_err());
    }

    #[test]
    fn capture_limit_is_negotiated_and_untrusted_rates_are_rejected() {
        for max_fps in [0, 30, 60, 120, 240] {
            let config = anyremote_probe::video_wire::Config {
                max_fps,
                ..Default::default()
            };
            let mut wire = vec![];
            write_media_hello(&mut wire, "token", None, config).unwrap();
            assert_eq!(read_session_hello(&mut &wire[..]).unwrap().video, config);
        }
        let bad = anyremote_probe::video_wire::Config {
            max_fps: 241,
            ..Default::default()
        };
        assert!(write_media_hello(&mut vec![], "token", None, bad).is_err());
        let mut wire = vec![];
        write_json(
            &mut wire,
            &Hello {
                protocol: PROTOCOL.into(),
                token: "token".into(),
                audio_session: None,
                microphone: false,
                passkey: false,
                exchange: false,
                video: bad,
            },
            MAX_HELLO_BYTES,
        )
        .unwrap();
        assert!(read_session_hello(&mut &wire[..]).is_err());
    }

    #[test]
    fn audio_session_is_explicit_bounded_and_cannot_enter_a_visual_only_reader() {
        let nonce = "0123456789abcdef0123456789abcdef";
        let mut wire = Vec::new();
        write_session_hello(&mut wire, "token", Some(nonce.into())).unwrap();
        let hello = read_session_hello(&mut &wire[..]).unwrap();
        assert_eq!(hello.audio_session.as_deref(), Some(nonce));
        assert!(read_hello(&mut &wire[..]).is_err());
        for value in ["", "too-short", "zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz"] {
            assert!(write_session_hello(&mut Vec::new(), "token", Some(value.into())).is_err());
        }
    }

    #[test]
    fn click_coordinates_must_belong_to_the_announced_frame() {
        for (x, y, width, height) in [(2, 0, 2, 1), (0, 1, 2, 1), (0, 0, 0, 0), (0, 0, 4097, 1)] {
            let request = Request {
                seq: 0,
                events: vec![InputEvent::Click {
                    geometry_generation: 1,
                    x,
                    y,
                    width,
                    height,
                }],
            };
            let mut wire = Vec::new();
            write_json(&mut wire, &request, MAX_JSON_BYTES).unwrap();
            assert!(read_request(&mut Cursor::new(wire)).is_err());
        }
    }

    #[test]
    fn movement_and_metadata_round_trip_without_a_new_image() {
        let request = Request {
            seq: 15,
            events: vec![InputEvent::Move {
                geometry_generation: 1,
                x: 20,
                y: 10,
                width: 640,
                height: 400,
            }],
        };
        let metadata = Response {
            ime: None,
            scene_revision: 0,
            surfaces: vec![],
            surface: None,
            width: 0,
            height: 0,
            cursor: Some(CursorInfo {
                shape: CursorShape::Custom,
            }),
            caret: Some(CaretRect {
                x: 32,
                y: 15,
                width: 1,
                height: 20,
            }),
            ..response()
        };
        let mut wire = Vec::new();
        write_request(&mut wire, &request).unwrap();
        write_response(&mut wire, &metadata, &[]).unwrap();
        let mut wire = Cursor::new(wire);
        assert_eq!(read_request(&mut wire).unwrap(), request);
        assert_eq!(read_response(&mut wire).unwrap(), (metadata, vec![]));
    }

    #[test]
    fn rejects_untrusted_movement_and_caret_bounds() {
        let mut wire = Vec::new();
        write_json(
            &mut wire,
            &Request {
                seq: 0,
                events: vec![InputEvent::Move {
                    geometry_generation: 1,
                    x: 2,
                    y: 0,
                    width: 2,
                    height: 1,
                }],
            },
            MAX_JSON_BYTES,
        )
        .unwrap();
        assert!(read_request(&mut Cursor::new(wire)).is_err());
        for caret in [
            CaretRect {
                x: -1,
                y: 0,
                width: 1,
                height: 1,
            },
            CaretRect {
                x: i32::MAX,
                y: 0,
                width: u32::MAX,
                height: 1,
            },
            CaretRect {
                x: 0,
                y: 0,
                width: 0,
                height: 1,
            },
        ] {
            let mut wire = Vec::new();
            write_json(
                &mut wire,
                &Response {
                    ime: None,
                    scene_revision: 0,
                    surfaces: vec![],
                    surface: None,
                    caret: Some(caret),
                    ..response()
                },
                MAX_JSON_BYTES,
            )
            .unwrap();
            assert!(read_response(&mut Cursor::new(wire)).is_err());
        }
    }

    #[test]
    fn button_transitions_and_cancellation_preserve_order_across_messages() {
        let events = [
            InputEvent::PointerBegin {
                button: MouseButton::Left,
                gesture_id: 1,
                geometry_generation: 1,
                x: 30,
                y: 10,
                width: 640,
                height: 400,
            },
            InputEvent::Move {
                geometry_generation: 1,
                x: 70,
                y: 10,
                width: 640,
                height: 400,
            },
            InputEvent::PointerButton {
                gesture_id: 1,
                button: MouseButton::Left,
                down: false,
            },
            InputEvent::CancelPointer,
        ];
        let mut wire = Vec::new();
        for (seq, event) in events.iter().enumerate() {
            write_request(
                &mut wire,
                &Request {
                    seq: seq as u64,
                    events: vec![event.clone()],
                },
            )
            .unwrap();
        }
        let mut wire = Cursor::new(wire);
        for (seq, event) in events.into_iter().enumerate() {
            assert_eq!(
                read_request(&mut wire).unwrap(),
                Request {
                    seq: seq as u64,
                    events: vec![event]
                }
            );
        }
    }

    #[test]
    fn physical_font_metadata_round_trips_without_a_new_pixel_frame() {
        let style = TextStyle {
            font_family: "Example Sans".into(),
            em_height_px: 18.5,
            weight: 400,
            italic: false,
            foreground_rgb: Some(0x123456),
            background_rgb: None,
        };
        let frame = Response {
            ime: None,
            scene_revision: 0,
            surfaces: vec![],
            surface: None,
            width: 0,
            height: 0,
            text_style: Some(style),
            ..response()
        };
        let mut wire = Vec::new();
        write_response(&mut wire, &frame, &[]).unwrap();
        assert_eq!(
            read_response(&mut Cursor::new(wire)).unwrap(),
            (frame, vec![])
        );
    }

    #[test]
    fn font_metadata_rejects_unknown_units_and_unbounded_values() {
        let valid = TextStyle {
            font_family: "Example Sans".into(),
            em_height_px: 19.0,
            weight: 400,
            italic: false,
            foreground_rgb: None,
            background_rgb: None,
        };
        for em in [f32::NAN, f32::INFINITY, 0.0, -2.0, 513.0] {
            assert!(
                validate_text_style(&TextStyle {
                    em_height_px: em,
                    ..valid.clone()
                })
                .is_err()
            );
        }
        for family in ["".into(), " ".into(), "bad\0name".into(), "x".repeat(129)] {
            assert!(
                validate_text_style(&TextStyle {
                    font_family: family,
                    ..valid.clone()
                })
                .is_err()
            );
        }
        assert!(
            validate_text_style(&TextStyle {
                weight: 0,
                ..valid.clone()
            })
            .is_err()
        );
        assert!(
            validate_text_style(&TextStyle {
                weight: 1001,
                ..valid.clone()
            })
            .is_err()
        );
        assert!(
            validate_text_style(&TextStyle {
                foreground_rgb: Some(0xff123456),
                ..valid
            })
            .is_err()
        );
    }

    fn raw_key() -> KeyIdentity {
        KeyIdentity {
            virtual_key: 0xa3,
            scan_code: 0x1d,
            extended: true,
        }
    }

    #[test]
    fn raw_keyboard_reset_repeats_and_ack_round_trip() {
        let request = Request {
            seq: 5,
            events: vec![
                InputEvent::KeyboardReset { epoch: 1 },
                InputEvent::KeyEvent {
                    epoch: 1,
                    key: raw_key(),
                    down: true,
                    repeat: false,
                    repeat_count: 3,
                    system: false,
                },
            ],
        };
        let frame = Response {
            ime: None,
            scene_revision: 0,
            surfaces: vec![],
            surface: None,
            keyboard_state: KeyboardState {
                epoch: 1,
                synchronized: true,
                pressed: vec![raw_key()],
            },
            ..response()
        };
        let mut wire = Vec::new();
        write_request(&mut wire, &request).unwrap();
        write_response(&mut wire, &frame, &[0; 8]).unwrap();
        let mut wire = Cursor::new(wire);
        assert_eq!(read_request(&mut wire).unwrap(), request);
        assert_eq!(read_response(&mut wire).unwrap().0, frame);
    }

    #[test]
    fn raw_wire_rejects_unbounded_repeats_and_ambiguous_up() {
        for (down, repeat, repeat_count) in [
            (true, false, 0),
            (true, true, 33),
            (false, true, 1),
            (false, false, 2),
        ] {
            let request = Request {
                seq: 1,
                events: vec![InputEvent::KeyEvent {
                    epoch: 1,
                    key: raw_key(),
                    down,
                    repeat,
                    repeat_count,
                    system: false,
                }],
            };
            let mut wire = Vec::new();
            write_json(&mut wire, &request, MAX_JSON_BYTES).unwrap();
            assert!(read_request(&mut Cursor::new(wire)).is_err());
        }
        for key in [
            KeyIdentity {
                scan_code: 0xe01d,
                ..raw_key()
            },
            KeyIdentity {
                virtual_key: 0x13,
                scan_code: 0x45,
                extended: false,
            },
            KeyIdentity {
                virtual_key: 0xe7,
                scan_code: 0,
                extended: false,
            },
            KeyIdentity {
                virtual_key: 1,
                scan_code: 0,
                extended: false,
            },
        ] {
            assert!(validate_key_identity(key).is_err());
        }
        assert!(
            validate_key_identity(KeyIdentity {
                virtual_key: 0x13,
                scan_code: 0,
                extended: false
            })
            .is_ok()
        );
        // Ordinary Alt, Win, function keys and editing keys have no shortcut list.
        for virtual_key in [0xa4, 0x5b, 0x70, 0x73, 0x87, 0x41] {
            assert!(
                validate_key_identity(KeyIdentity {
                    virtual_key,
                    scan_code: 0,
                    extended: false
                })
                .is_ok()
            );
        }
    }

    #[test]
    fn keyboard_ack_rejects_duplicate_physical_keys_even_when_vk_changes() {
        let frame = Response {
            ime: None,
            scene_revision: 0,
            surfaces: vec![],
            surface: None,
            keyboard_state: KeyboardState {
                epoch: 3,
                synchronized: true,
                pressed: vec![
                    raw_key(),
                    KeyIdentity {
                        virtual_key: 0x11,
                        ..raw_key()
                    },
                ],
            },
            ..response()
        };
        let mut wire = Vec::new();
        write_json(&mut wire, &frame, MAX_JSON_BYTES).unwrap();
        assert!(read_response(&mut Cursor::new(wire)).is_err());
        assert!(!raw_key().same_physical_key(KeyIdentity {
            extended: false,
            ..raw_key()
        }));
    }
    fn source_geometry() -> SourceGeometry {
        SourceGeometry {
            generation: 9,
            physical_width: 2,
            physical_height: 1,
            actual_dpi: 96,
            applied_viewport_request_generation: 3,
            requested_client_dpi: 144,
            constrained: false,
            dpi_mismatch: true,
            pending_frame: false,
            detail: "existing source DPI retained".into(),
        }
    }
    #[test]
    fn viewport_is_bounded_and_independent_from_keyboard_batches() {
        let spec = ViewportSpec {
            window_mode: WindowMode::Normal,
            physical_width: 1600,
            physical_height: 900,
            client_dpi: 144,
            request_generation: 3,
        };
        let request = Request {
            seq: 7,
            events: vec![InputEvent::Viewport { spec }],
        };
        let mut bytes = vec![];
        write_request(&mut bytes, &request).unwrap();
        assert_eq!(read_request(&mut Cursor::new(bytes)).unwrap(), request);
        for invalid_spec in [
            ViewportSpec {
                client_dpi: 0,
                ..spec
            },
            ViewportSpec {
                physical_width: 16385,
                ..spec
            },
            ViewportSpec {
                physical_height: 0,
                ..spec
            },
            ViewportSpec {
                request_generation: 0,
                ..spec
            },
        ] {
            assert!(
                write_request(
                    &mut vec![],
                    &Request {
                        seq: 8,
                        events: vec![InputEvent::Viewport { spec: invalid_spec }]
                    }
                )
                .is_err()
            );
        }
        assert!(
            write_request(
                &mut vec![],
                &Request {
                    seq: 9,
                    events: vec![
                        InputEvent::Viewport { spec },
                        InputEvent::KeyboardReset { epoch: 1 }
                    ]
                }
            )
            .is_err()
        );
        assert!(
            write_request(
                &mut vec![],
                &Request {
                    seq: 10,
                    events: vec![InputEvent::Move {
                        geometry_generation: 0,
                        x: 0,
                        y: 0,
                        width: 2,
                        height: 1
                    }]
                }
            )
            .is_err()
        );
    }
    #[test]
    fn pending_or_mismatched_source_geometry_cannot_label_pixel_frames() {
        let mut response = response();
        response.geometry = Some(source_geometry());
        let mut bytes = vec![];
        write_response(&mut bytes, &response, &[0; 8]).unwrap();
        assert_eq!(read_response(&mut Cursor::new(bytes)).unwrap().0, response);
        response.geometry.as_mut().unwrap().pending_frame = true;
        assert!(write_response(&mut vec![], &response, &[0; 8]).is_err());
        response.width = 0;
        response.height = 0;
        write_response(&mut vec![], &response, &[]).unwrap();
        response.geometry.as_mut().unwrap().pending_frame = false;
        response.width = 1;
        response.height = 2;
        assert!(write_response(&mut vec![], &response, &[0; 8]).is_err());
        response.width = 0;
        response.height = 0;
        response.geometry.as_mut().unwrap().physical_width = 8192;
        // Honest native metadata may exceed the capture limit before adaptation;
        // it never authorizes an oversized pixel allocation.
        write_response(&mut vec![], &response, &[]).unwrap();
    }
}
