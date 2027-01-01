use serde::{Deserialize, Serialize};
use std::{fmt, num::NonZeroU64};

pub const PROTOCOL_VERSION: u32 = 4;
pub const MAX_MAPPED_WINDOWS: usize = 16;
pub const MAX_WORKSPACE_MONITORS: usize = 8;

fn is_false(value: &bool) -> bool {
    !value
}

fn is_zero_offset(value: &[i32; 2]) -> bool {
    *value == [0, 0]
}

/// Active Windows input desktop observed in the locally bound Windows session.
/// Winlogon identifies a desktop name. Its dialog or lock reason is unknown.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum InputDesktopState {
    DefaultActive,
    WinlogonDesktop,
    OtherDesktop,
    Unknown,
    AuthorityUnavailable,
}

mod assets;
pub use assets::*;
mod conversions;
mod launchers;
pub use launchers::{validate_application_query, validate_executable_path};
mod validation;

/// Nonzero correlation for exactly one request and its terminal reply.
/// Unsolicited events have no request ID. JSON represents this as an integer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct RequestId(NonZeroU64);

impl RequestId {
    pub const fn new(value: u64) -> Option<Self> {
        match NonZeroU64::new(value) {
            Some(value) => Some(Self(value)),
            None => None,
        }
    }

    /// Use at log/UI boundaries; retain the type for request correlation.
    pub const fn get(self) -> u64 {
        self.0.get()
    }
}

impl fmt::Display for RequestId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// Server-observed geometry. Rectangles and origin use physical screen pixels.
/// Wire data never reconstructs a native input target or window lifetime.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Geometry {
    pub position_revision: u64,
    pub layout_revision: u64,
    pub input_revision: u64,
    pub window: [i32; 4],
    pub client: [i32; 4],
    pub capture_origin: [i32; 2],
}

/// Native text observation geometry. It does not claim a capture origin or
/// describe a presented image; future candidate placement must join matching
/// window revisions with an actual surface mapping.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TextGeometry {
    pub position_revision: u64,
    pub layout_revision: u64,
    pub input_revision: u64,
    pub window: [i32; 4],
    pub client: [i32; 4],
    pub dpi: u32,
}

/// Identifies the press whose native move loop produced a directory position.
/// This is placement feedback only. Pointer input still names a presented mapping.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RootTranslation {
    pub attachment: u64,
    pub press: RequestId,
    /// A caption hit at the press origin followed by an observed, held root
    /// translation. A viewer may position its local frame at the pointer grip.
    /// All input, including the eventual physical UP, still belongs to the APP.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub caption_drag: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowInfo {
    pub window_id: u64,
    pub app_id: u64,
    pub role: WindowRole,
    pub parent_window_id: Option<u64>,
    pub title: String,
    /// Optional human-readable application name observed from the verified
    /// source process or package metadata. Presentation-only; grants no authority.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_name: Option<String>,
    /// Optional taskbar/application grouping identity matching Windows' native
    /// grouping key (explicit window AppUserModelID, packaged AUMID, or
    /// canonical executable path, hashed on the host). Presentation-only;
    /// grants no authority.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_group_id: Option<String>,
    pub process_id: u32,
    /// Creation FILETIME of the verified source process. Together with the PID
    /// this identifies an instance within this session; it grants no authority.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub process_start_time: Option<u64>,
    /// Effective DPI reported for this particular source window.
    pub dpi: u32,
    /// Scale of the display containing this HWND. Captured client rectangles
    /// are in physical pixels, including Windows scaling of legacy windows.
    pub monitor_dpi: u32,
    pub geometry: Geometry,
    pub visible: bool,
    pub enabled: bool,
    pub minimized: bool,
    pub foreground: bool,
    /// Observed native frame capabilities. Absence means unknown, not false.
    /// This is presentation metadata, never authority to operate the window.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frame: Option<WindowFrame>,
    /// Observed native show state. Absence means unknown, not normal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<WindowMode>,
    /// Transient top-level popup surface (such as a notification-area context
    /// menu). Client viewers present it frameless, skip-taskbar, and topmost
    /// near the triggering pointer without moving or resizing the host window.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub transient_popup: bool,
    /// Optional remote physical screen anchor `[x, y]` of the tray click or
    /// hover that triggered this transient popup. Clients pair it with their
    /// local tray anchor to translate the popup natively beside the local icon.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub popup_anchor_remote: Option<[i32; 2]>,
    /// Standalone top-level interactive overlay surface (such as a floating
    /// password prompt, SSH approval card, or quick palette) admitted without
    /// an owning ordinary application window. Client viewers auto-map newly
    /// opened overlays topmost and skip-taskbar at their remote screen position.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub floating_overlay: bool,
    /// Whether the source window carries `WS_EX_NOACTIVATE`. Client viewers
    /// show it passively without stealing focus and deliver clicks without
    /// waiting for remote foreground activation.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub no_activate: bool,
    /// Whether the source window currently covers its full remote monitor
    /// (`rcMonitor`), extending over the taskbar or running borderless fullscreen.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub fullscreen: bool,
}

/// Native frame capabilities observed for this source window.
/// Custom application chrome may provide additional controls independently.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowFrame {
    pub system_caption: bool,
    pub can_minimize: bool,
    pub can_maximize: bool,
    pub can_resize: bool,
}

/// Confirmed native show state, independent of the client's viewport extent.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum WindowMode {
    Normal,
    Maximized,
    Minimized,
}

/// Explicit native-state intent. Restore preserves the native restore target;
/// ShowNormal explicitly leaves maximized or minimized state.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum WindowModeAction {
    Minimize,
    Maximize,
    Restore,
    ShowNormal,
}

/// Confirmed native relationship; `Owned` does not imply modal behavior.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum WindowRole {
    Independent,
    Owned,
    Menu,
}

/// How the source display served a client's requested viewport.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum WindowViewportMode {
    /// An authorized remote display is rendering at the requested monitor DPI.
    /// Legacy applications may still report a different window DPI.
    Adapted,
    /// The source kept its display scale and converted the requested client extent.
    Preserved,
    /// The remote display uses a neighboring scale. Source sizes are physical
    /// pixels at the reported monitor DPI; the local viewport keeps its own DPI.
    Adjusted,
}

/// Native hit at a physical pixel of the presented root window. Only Caption
/// and the eight resize borders authorize a local frame gesture.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum WindowHit {
    Client,
    Caption,
    Left,
    Right,
    Top,
    Bottom,
    TopLeft,
    TopRight,
    BottomLeft,
    BottomRight,
    Other,
}

/// Locally authorized source of a view. IDs never expose native handles.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ViewTarget {
    Window { app_id: u64, window_id: u64 },
    Desktop { display_id: u64 },
}

impl ViewTarget {
    pub fn window_id(self) -> Option<u64> {
        match self {
            Self::Window { window_id, .. } => Some(window_id),
            Self::Desktop { .. } => None,
        }
    }

    pub fn app_id(self) -> Option<u64> {
        match self {
            Self::Window { app_id, .. } => Some(app_id),
            Self::Desktop { .. } => None,
        }
    }
}

/// One observed display lifetime on the authorized ordinary desktop.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisplayInfo {
    pub display_id: u64,
    pub name: String,
    pub revision: u64,
    pub bounds: [i32; 4],
    pub dpi: u32,
    pub primary: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ViewInfo {
    Window(WindowInfo),
    Desktop(DisplayInfo),
}

impl ViewInfo {
    pub fn target(&self) -> ViewTarget {
        match self {
            Self::Window(window) => ViewTarget::Window {
                app_id: window.app_id,
                window_id: window.window_id,
            },
            Self::Desktop(display) => ViewTarget::Desktop {
                display_id: display.display_id,
            },
        }
    }
}

/// One connection's view, independent of the lifetime of its APP or display.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attachment {
    pub id: u64,
    pub connection_id: u64,
    pub target: ViewTarget,
}

/// A host-configured launch entry. Executable paths and command lines stay local.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LauncherInfo {
    pub id: String,
    pub label: String,
}

/// Compact base64 serde helper for JSON control messages carrying binary
/// blobs (tray icon PNGs, toast icons, custom cursor planes). Accepts either
/// base64 strings or legacy JSON byte arrays during deserialization so rolling
/// host/client updates remain seamless.
mod wire_bytes {
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    use serde::{Deserializer, Serializer, de};
    use std::fmt;

    const MAX_RAW_BYTES: usize = 128 * 1024;
    const MAX_ENCODED_LEN: usize = MAX_RAW_BYTES.div_ceil(3) * 4;

    pub fn serialize<S: Serializer>(bytes: &[u8], serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&STANDARD.encode(bytes))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<u8>, D::Error> {
        struct WireBytesVisitor;
        impl<'de> de::Visitor<'de> for WireBytesVisitor {
            type Value = Vec<u8>;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a base64 string or byte sequence")
            }

            fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
                if v.len() > MAX_ENCODED_LEN {
                    return Err(E::custom("binary field exceeds byte limit"));
                }
                STANDARD.decode(v).map_err(E::custom)
            }

            fn visit_seq<A: de::SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let mut out = Vec::with_capacity(seq.size_hint().unwrap_or(0).min(MAX_RAW_BYTES));
                while let Some(byte) = seq.next_element::<u8>()? {
                    if out.len() >= MAX_RAW_BYTES {
                        return Err(de::Error::custom("binary field exceeds byte limit"));
                    }
                    out.push(byte);
                }
                Ok(out)
            }
        }
        deserializer.deserialize_any(WireBytesVisitor)
    }
}

mod opt_wire_bytes {
    use serde::{Deserializer, Serializer, de};
    use std::fmt;

    pub fn serialize<S: Serializer>(
        bytes: &Option<Vec<u8>>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        match bytes {
            Some(data) => super::wire_bytes::serialize(data, serializer),
            None => serializer.serialize_none(),
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<Vec<u8>>, D::Error> {
        struct OptVisitor;
        impl<'de> de::Visitor<'de> for OptVisitor {
            type Value = Option<Vec<u8>>;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("null, a base64 string, or a byte sequence")
            }

            fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(None)
            }

            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(None)
            }

            fn visit_some<D2: Deserializer<'de>>(
                self,
                deserializer: D2,
            ) -> Result<Self::Value, D2::Error> {
                super::wire_bytes::deserialize(deserializer).map(Some)
            }
        }
        deserializer.deserialize_option(OptVisitor)
    }
}

/// One live notification-area tray icon observed on the authorized ordinary desktop.
/// Identifiers are host-scoped strings and never expose native HWNDs.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrayIconInfo {
    pub icon_id: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_name: Option<String>,
    /// Opaque host taskbar grouping token matching `WindowInfo::app_group_id`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_group_id: Option<String>,
    /// Root process ID owning this live tray icon (used for deduplicated
    /// mapped-tray process-loopback audio capture when no window is mapped).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub process_id: Option<u32>,
    /// Optional PNG artwork snapshot (at most 64 KiB, base64-encoded on wire).
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "opt_wire_bytes"
    )]
    pub icon_png: Option<Vec<u8>>,
    /// When `true` on an incremental `TrayIconsChanged` broadcast, `icon_png`
    /// is omitted because the client already has the artwork bytes cached
    /// (either unchanged from the prior frame or keyed by `icon_frame_key`).
    #[serde(default, skip_serializing_if = "is_false")]
    pub icon_png_unchanged: bool,
    /// Stable content key for the current non-blank artwork frame. When a
    /// dynamic tray icon cycles back to a recently transmitted frame (e.g.
    /// two-frame alternation, blank-blink recovery, or multi-frame spinner),
    /// the host sends `icon_frame_key` without resending `icon_png`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon_frame_key: Option<u64>,
    /// True when the remote tray icon is currently displaying an explicit
    /// transparent/blank frame (e.g. blink off-cycle). Clients mirror this in
    /// the native taskbar while retaining the last visible artwork in UI lists.
    #[serde(default, skip_serializing_if = "is_false")]
    pub icon_blank: bool,
}

/// Explicit user activation forwarded from an opted-in local tray mirror.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum TrayIconAction {
    PrimaryClick,
    DoubleClick,
    ContextClick,
    /// Pointer dwelled over a mirrored tray icon (triggers hover flyouts such
    /// as WeChat/QQ unread message previews without stealing focus).
    Hover,
    /// Pointer left both the mirrored tray icon and its hover flyout.
    HoverLeave,
}

/// One live remote Windows Toast notification mirrored to the client.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SystemNotification {
    /// Host-scoped Windows `UserNotification::Id`.
    pub notification_id: u32,
    /// Human-readable source application name when available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_name: Option<String>,
    /// Opaque host taskbar grouping token matching `WindowInfo::app_group_id`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_group_id: Option<String>,
    /// Primary notification heading line.
    pub title: String,
    /// Secondary notification body lines.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub body: Vec<String>,
    /// Optional PNG source application icon artwork (at most 64 KiB, base64-encoded on wire).
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "opt_wire_bytes"
    )]
    pub icon_png: Option<Vec<u8>>,
    /// Unix timestamp in milliseconds when the notification was created.
    #[serde(default)]
    pub created_at_unix_ms: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum AppState {
    Starting,
    Running,
    CloseRequested,
}

/// A process-lifetime APP, independent of connections, views and window count.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppInfo {
    pub app_id: u64,
    pub launcher_id: Option<String>,
    pub label: String,
    /// Diagnostic only; the host retains the native process identity.
    pub process_id: Option<u32>,
    pub state: AppState,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum WindowsSessionState {
    RemoteAllowed,
    /// Remote input is denied; native release / return has not completed yet.
    Returning,
    LocalOnly,
    Unavailable,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum WindowsSessionReason {
    ExplicitReturn,
    LocalTakeover,
    Locked,
    Disconnected,
    SecureDesktop,
    Logoff,
    Unavailable,
}

/// Windows logon identity and local authority, not the network host incarnation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowsSessionInfo {
    pub windows_session_id: u32,
    /// Stable SHA-256 hex digest of native SessionIdentity. Never sends user SID,
    /// logon authentication ID or original lock-state details to the peer.
    pub session_identity: String,
    /// Nonzero grant allocated by the local host/broker, never by a network peer.
    pub generation: u64,
    pub revision: u64,
    pub state: WindowsSessionState,
    pub reason: Option<WindowsSessionReason>,
    pub cleanup: CleanupResult,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ControlRequest {
    pub id: RequestId,
    pub command: Command,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Command {
    ListLaunchers,
    /// Read a configured launcher's icon without launching or attaching it.
    /// Requires launcher_icons in this connection's Launchers reply.
    ReadLauncherIcon {
        launcher_id: String,
    },
    /// Requires app_search in this connection's Launchers reply. Results are
    /// locally configured/discovered launcher IDs, never executable paths.
    SearchApplications {
        query: String,
    },
    /// Requires launch_by_path in this connection's Launchers reply. This is
    /// exactly one absolute remote executable path, never a command line.
    /// Native admission still verifies the file and local-disk ownership.
    LaunchExecutable {
        path: String,
        /// Confirm these exclusive displays before creating the managed process.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        workspace: Option<ViewerWorkspace>,
    },
    ListApps,
    LaunchApp {
        launcher_id: String,
        /// Confirm these exclusive displays before creating the managed process.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        workspace: Option<ViewerWorkspace>,
    },
    /// Requests normal application close. It never authorizes process termination.
    /// Ask only the independent root of this retained attachment to close normally.
    RequestWindowClose {
        attachment: u64,
    },
    /// Requests normal close (`WM_CLOSE`) on an authorized independent window
    /// in the current catalog (for example from a taskbar preview thumbnail
    /// before the window has been mapped). Never authorizes process termination.
    CloseWindow {
        window_id: u64,
    },
    CloseApp {
        app_id: u64,
    },
    WindowsSessionStatus,
    /// Return authority locally. There is deliberately no network Resume command.
    ReturnLocal {
        expected_revision: u64,
    },
    ListWindows,
    /// Read one asset for an authorized independent window in this connection's catalog.
    ReadWindowAsset {
        window_id: u64,
        kind: WindowAssetKind,
    },
    /// Capture the attached APP's process tree under an explicit local audio grant.
    StartAppAudio {
        attachment: u64,
        #[serde(default, skip_serializing_if = "crate::audio::AudioProfile::is_pcm")]
        profile: crate::audio::AudioProfile,
    },
    /// Capture an actively watched/mapped tray icon's owning process tree under
    /// an explicit local audio grant (for apps minimized to tray without a
    /// mapped window). Replies with `AppAudioStarted` using a host-allocated
    /// synthetic attachment ID and stops via `StopAppAudio`.
    StartTrayAudio {
        icon_id: String,
        #[serde(default, skip_serializing_if = "crate::audio::AudioProfile::is_pcm")]
        profile: crate::audio::AudioProfile,
    },
    StopAppAudio {
        attachment: u64,
        generation: u64,
    },
    /// Request an explicitly configured remote virtual microphone route.
    RequestMicrophone {
        attachment: u64,
    },
    StopMicrophone {
        attachment: u64,
        generation: u64,
    },
    /// Start session-scoped microphone uplink (works across APP windows and Full Desktop).
    StartSessionMicrophone {
        #[serde(default, skip_serializing_if = "crate::audio::AudioProfile::is_pcm")]
        profile: crate::audio::AudioProfile,
    },
    /// Stop session-scoped microphone uplink.
    StopSessionMicrophone {
        generation: u64,
    },
    ListDisplays,
    Attach {
        window_id: u64,
    },
    AttachDesktop {
        display_id: u64,
    },
    /// Select an existing view after the previous input/text lease is clean.
    /// This does not activate the native APP or establish a keyboard epoch.
    SelectView {
        attachment: u64,
    },
    Detach {
        attachment: u64,
    },
    Activate {
        attachment: u64,
    },
    /// Requested physical client area, not an outer window rectangle.
    Resize {
        attachment: u64,
        size: [u32; 2],
    },
    /// Local physical client extent and effective DPI of the client's display.
    SetWindowViewport {
        /// Physical desktop of the selected viewer on a negotiated exclusive workspace.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        workspace: Option<ViewerWorkspace>,
        attachment: u64,
        size: [u32; 2],
        dpi: u32,
    },
    /// Front-to-back order of the visible mapped APP clients, relative to the
    /// selected client. Requires Welcome.mapped_window_layout.
    SetMappedWindowLayout {
        /// Physical desktop of the selected viewer on a negotiated exclusive workspace.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        workspace: Option<ViewerWorkspace>,
        generation: u64,
        anchor: u64,
        windows: Vec<MappedWindowLayoutEntry>,
    },
    /// Requires Welcome.window_mode_control. Generation is a nonzero intent
    /// generation scoped to the attachment, not a frame or input epoch.
    SetWindowMode {
        attachment: u64,
        generation: u64,
        action: WindowModeAction,
    },
    /// Read-only hit test at the physical image pixel of an authorized mapping.
    WindowHitTest {
        /// Render the authenticated native drag visual in a separate local layer.
        #[serde(default, skip_serializing_if = "is_false")]
        detached_feedback: bool,
        /// The viewer can report independent destination pixels from this
        /// acknowledged layout if the Host echoes it for the source press.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        layout_generation: Option<u64>,
        /// Route a named destination through its own live attachment and presented frame.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        presented_landings: bool,
        attachment: u64,
        mapping_id: u64,
        window_id: u64,
        point: [i32; 2],
    },
    RequestKeyframe {
        attachment: u64,
    },
    /// Enumerate live notification-area tray icons. Requires Welcome.tray_icons.
    ListTrayIcons,
    /// Declare which remote tray icons this connection has explicitly opted in
    /// to mirroring. Empty clears all watched icons for this connection.
    SetTrayIconWatch {
        icon_ids: Vec<String>,
    },
    /// Deliver a primary, double, or context activation to a live remote tray icon.
    ActivateTrayIcon {
        icon_id: String,
        action: TrayIconAction,
    },
    /// Opt in or out of unsolicited `ServerEvent::NotificationPosted` and
    /// `ServerEvent::NotificationRemoved` events. Requires `Welcome.notifications`.
    SetNotificationWatch {
        enabled: bool,
    },
    /// Activate the remote application owning a mirrored notification and clear it.
    ActivateNotification {
        notification_id: u32,
    },
    /// Dismiss a mirrored notification on the remote host without activating its app.
    DismissNotification {
        notification_id: u32,
    },
    /// Opt in or out of unsolicited `ServerEvent::MediaControlsChanged` updates.
    /// Requires `Welcome.media_controls`.
    SetMediaControlsWatch {
        enabled: bool,
    },
    /// Invoke a playback transport action on the remote SMTC session owning `window_id`.
    InvokeMediaControl {
        window_id: u64,
        action: MediaControlAction,
    },
    /// Opt in or out of unsolicited `ServerEvent::CursorChanged` updates.
    /// Requires `Welcome.cursor_shape`.
    SetCursorWatch {
        enabled: bool,
    },
    /// Advisory hint listing currently attached APP views that are completely
    /// occluded (or minimized) on the client desktop so the host can drop them
    /// to an ultra-low preview bitrate/FPS tier. Requires `Welcome.window_occlusion`.
    SetWindowOcclusion {
        attachments: Vec<u64>,
    },
    /// Configure downlink video codec and persistent `ARV2` stream framing for
    /// this connection. Requires `Welcome.video_config`.
    ConfigureVideo {
        codec: crate::media::VideoCodec,
        #[serde(default, skip_serializing_if = "is_false")]
        persistent_stream: bool,
    },
    /// Forward bounded client-side video/pipeline diagnostic lines so the host
    /// log (`host.stderr.log`) captures both ends of a live session without
    /// manual log collection. Requires `Welcome.client_telemetry`.
    ReportClientDiagnostics {
        lines: Vec<String>,
    },
    /// Report the connecting client's hostname / device display name so the
    /// host can persist a recognizable label in its authorized-client registry
    /// (for example, replacing the placeholder label of an exported pairing
    /// bundle). Requires `Welcome.client_identity`.
    IdentifyClient {
        name: String,
    },
    Status,
}

/// Playback transport action invoked from a mirrored taskbar preview toolbar
/// or client-side Windows System Media Transport Controls (SMTC).
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaControlAction {
    Previous,
    PlayPause,
    Next,
    Play,
    Pause,
    Stop,
}

/// Live SMTC playback controls associated with one remote window.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct WindowMediaControls {
    pub window_id: u64,
    pub playing: bool,
    pub can_previous: bool,
    pub can_play_pause: bool,
    pub can_next: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artist: Option<String>,
}

/// Standard Windows system cursor identifiers synced natively without bitmaps.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum StandardCursor {
    Arrow,
    IBeam,
    Wait,
    Cross,
    UpArrow,
    SizeNwSe,
    SizeNeSw,
    SizeWe,
    SizeNs,
    SizeAll,
    No,
    Hand,
    AppStarting,
    Help,
    Pin,
    Person,
}

/// Remote mouse cursor appearance synced to the local viewer surface.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum CursorShape {
    Standard(StandardCursor),
    Hidden,
    Custom {
        size: [u32; 2],
        hotspot: [u32; 2],
        masked: bool,
        /// Top-down BGRA pixels (`width * height * 4` bytes) for color cursors, or empty for monochrome.
        #[serde(with = "wire_bytes")]
        color: Vec<u8>,
        /// Top-down 1-bpp AND (or AND+XOR for monochrome) mask plane bytes matching `drag_feedback::Cursor`.
        #[serde(with = "wire_bytes")]
        mask: Vec<u8>,
    },
}

impl Command {
    /// Log control intent without executable paths or application search text.
    pub fn diagnostic(&self) -> serde_json::Value {
        match self {
            Self::LaunchExecutable { .. } => {
                serde_json::json!({"LaunchExecutable":{"path_redacted":true}})
            }
            Self::SearchApplications { .. } => {
                serde_json::json!({"SearchApplications":{"query_redacted":true}})
            }
            _ => serde_json::json!(self),
        }
    }
}

/// One local monitor in oriented physical desktop pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceMonitor {
    /// Half-open desktop rectangle, relative to the primary display.
    pub bounds: [i32; 4],
    /// Usable portion of this monitor after shell reservations.
    pub work: [i32; 4],
    /// Effective DPI reported on the client.
    pub dpi: u32,
}

/// A complete session topology. Connector zero corresponds to the primary.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ViewerWorkspace {
    pub monitors: Vec<WorkspaceMonitor>,
    /// Physical screen location of the presented root client area's first pixel.
    pub anchor_origin: [i32; 2],
}

impl ViewerWorkspace {
    /// Translate every monitor rectangle and `anchor_origin` by `offset` (used
    /// when coexisting console twin virtual monitors are positioned outside the
    /// host's physical desktop monitors).
    pub fn translated(&self, offset: [i32; 2]) -> anyhow::Result<Self> {
        let [dx, dy] = offset;
        let shift_rect = |r: [i32; 4]| -> anyhow::Result<[i32; 4]> {
            Ok([
                r[0].checked_add(dx)
                    .ok_or_else(|| anyhow::anyhow!("workspace x overflow"))?,
                r[1].checked_add(dy)
                    .ok_or_else(|| anyhow::anyhow!("workspace y overflow"))?,
                r[2].checked_add(dx)
                    .ok_or_else(|| anyhow::anyhow!("workspace x overflow"))?,
                r[3].checked_add(dy)
                    .ok_or_else(|| anyhow::anyhow!("workspace y overflow"))?,
            ])
        };
        let monitors = self
            .monitors
            .iter()
            .map(|m| {
                Ok(WorkspaceMonitor {
                    bounds: shift_rect(m.bounds)?,
                    work: shift_rect(m.work)?,
                    dpi: m.dpi,
                })
            })
            .collect::<anyhow::Result<Vec<_>>>()?;
        let anchor_origin = [
            self.anchor_origin[0]
                .checked_add(dx)
                .ok_or_else(|| anyhow::anyhow!("workspace anchor x overflow"))?,
            self.anchor_origin[1]
                .checked_add(dy)
                .ok_or_else(|| anyhow::anyhow!("workspace anchor y overflow"))?,
        ];
        Ok(Self {
            monitors,
            anchor_origin,
        })
    }

    pub fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            (1..=MAX_WORKSPACE_MONITORS).contains(&self.monitors.len()),
            "unsupported monitor count"
        );
        anyhow::ensure!(
            self.monitors[0].bounds[..2] == [0, 0],
            "primary origin must be zero"
        );
        for (i, m) in self.monitors.iter().enumerate() {
            let [l, t, r, b] = m.bounds;
            let [wl, wt, wr, wb] = m.work;
            anyhow::ensure!(
                m.bounds.iter().all(|v| (-81920..=81920).contains(v))
                    && (1..=16384).contains(&(r - l))
                    && (1..=16384).contains(&(b - t))
                    && wl >= l
                    && wt >= t
                    && wr <= r
                    && wb <= b
                    && wl < wr
                    && wt < wb
                    && (96..=480).contains(&m.dpi),
                "invalid workspace monitor"
            );
            for other in &self.monitors[..i] {
                let [x, y, u, v] = other.bounds;
                anyhow::ensure!(r <= x || l >= u || b <= y || t >= v, "overlapping monitors");
            }
        }
        anyhow::ensure!(
            self.anchor_origin
                .iter()
                .all(|v| (-131072..=131072).contains(v)),
            "invalid workspace anchor"
        );
        Ok(())
    }
}

/// Physical root-client rectangle on the measuring peer. The anchor's
/// origin is zero. The mapping identifies the picture used for the request,
/// including in the response measured after native placement.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MappedWindowLayoutEntry {
    pub attachment: u64,
    pub mapping_id: u64,
    pub origin: [i32; 2],
    pub size: [u32; 2],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MappedPointerPoint {
    pub attachment: u64,
    pub mapping_id: u64,
    /// Pixel in this attachment's presented image.
    pub point: [i32; 2],
}

/// One observed destination for an ordered physical press on the input stream.
/// The enclosing command always retains the origin attachment, epoch, mapping
/// and signed position in the original press image.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PointerGestureSample {
    /// ID of the DOWN request, including on that request itself.
    pub press: RequestId,
    /// `None` explicitly means the pointer is outside all eligible mappings.
    pub over: Option<MappedPointerPoint>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InputRequest {
    pub id: RequestId,
    pub attachment: u64,
    /// Physical landing for a mapped gesture or an offered source press. A
    /// source press may name other members only of its acknowledged layout.
    /// None inside the sample means the pointer is off those presented surfaces.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gesture: Option<PointerGestureSample>,
    /// Opt in on left DOWN using an eligible WindowHitTest offer. Following tagged
    /// PointerMove coordinates are in that press's original image space. Input
    /// remains with the source until the ordinary button UP.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observe_root_drag: Option<RequestId>,
    /// Also observe a source-owned root resize on this opted-in left DOWN.
    /// Requires `observe_root_drag`; following tagged pointer moves omit this
    /// flag and retain the original hit-test correlation.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub observe_root_resize: bool,
    pub command: InputCommand,
}
/// Native Windows direct touch or stylus/pen device class.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum PointerDevice {
    Touch,
    Pen,
}

/// Lifecycle phase of one contact in a native touch or pen frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum PointerPhase {
    Hover,
    Down,
    Update,
    Up,
    Cancel,
}

/// One contact sample in presented image coordinates.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PointerContact {
    pub id: u32,
    pub phase: PointerPhase,
    pub point: [i32; 2],
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub contact_size: Option<[u32; 2]>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pressure: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tilt: Option<[i32; 2]>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rotation: Option<u32>,
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub pen_flags: u32,
}

fn is_zero_u32(v: &u32) -> bool {
    *v == 0
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum InputCommand {
    /// Text edits share input authorization and ordering, but their native
    /// completion is asynchronous and never acknowledges a keyboard sequence.
    Text {
        epoch: u64,
        command: TextCommand,
    },
    Keyboard {
        sequence: u64,
        events: Vec<KeyboardEvent>,
    },
    /// Begin a new input epoch with the user's actual button DOWN. The sequence
    /// and epoch replace one keyboard reset; do not send another reset afterward.
    /// The host validates the presented mapping and native hit target before
    /// injecting. Acknowledgement confirms ownership, not application activation.
    BeginClick {
        sequence: u64,
        epoch: u64,
        mapping_id: u64,
        point: [i32; 2],
        button: Button,
    },
    /// Point is relative to the image identified by the server's mapping ID.
    PointerMove {
        epoch: u64,
        mapping_id: u64,
        point: [i32; 2],
    },
    /// Unfocused hover pointer movement over an active or parked attachment.
    /// Carries no input epoch, never claims a lease, and never steals focus.
    /// Requires `hover_pointer` in `Welcome`.
    Hover {
        mapping_id: u64,
        point: [i32; 2],
    },
    /// Unfocused mouse wheel scroll over an active or parked attachment.
    /// Carries no input epoch, never claims a lease, and never steals focus.
    /// Requires `hover_pointer` in `Welcome`.
    HoverWheel {
        mapping_id: u64,
        point: [i32; 2],
        delta: i16,
        horizontal: bool,
    },
    Button {
        epoch: u64,
        mapping_id: u64,
        point: [i32; 2],
        button: Button,
        down: bool,
    },
    Wheel {
        epoch: u64,
        mapping_id: u64,
        point: [i32; 2],
        delta: i16,
        horizontal: bool,
    },
    /// Release native input and invalidate its epoch, retaining the view.
    /// Establish a fresh input epoch and inject the opening touch or pen frame
    /// atomically (parallel to `BeginClick` for mouse input).
    BeginPointer {
        sequence: u64,
        epoch: u64,
        mapping_id: u64,
        device: PointerDevice,
        contacts: Vec<PointerContact>,
    },
    /// Inject an atomic multi-touch (`Touch`) or stylus/pen (`Pen`) frame on
    /// the current synchronized input epoch.
    PointerFrame {
        epoch: u64,
        mapping_id: u64,
        device: PointerDevice,
        contacts: Vec<PointerContact>,
    },
    Release,
}

/// Explicit remote text-service operations. Generations are assigned by the
/// host and never reconstructed from a window handle or native context epoch.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum TextCommand {
    Open {
        window_id: u64,
    },
    /// Resume an APP's existing user-enabled service on the selected ordinary
    /// display. All identities refer to the current connection and presentation.
    OpenDesktop {
        window_id: u64,
        mapping_id: u64,
        input_revision: u64,
    },
    Snapshot {
        generation: u64,
    },
    Apply {
        generation: u64,
        operation: anyremote_text::Operation,
    },
    /// Exact-generation cleanup may use an old keyboard epoch after input
    /// invalidation. It never authorizes further text or key operations.
    Close {
        generation: u64,
    },
}

impl TextCommand {
    /// Validate public remote operations; Abort remains a host-owned primitive.
    pub fn validate(&self) -> anyhow::Result<()> {
        match self {
            Self::Open { window_id } => {
                anyhow::ensure!(*window_id != 0, "text window ID must be nonzero")
            }
            Self::OpenDesktop {
                window_id,
                mapping_id,
                input_revision,
            } => {
                anyhow::ensure!(
                    *window_id != 0 && *mapping_id != 0 && *input_revision != 0,
                    "desktop text requires a window, presented mapping and input revision"
                )
            }
            Self::Snapshot { generation } | Self::Close { generation } => {
                anyhow::ensure!(*generation != 0, "text generation must be nonzero")
            }
            Self::Apply {
                generation,
                operation,
            } => {
                anyhow::ensure!(*generation != 0, "text generation must be nonzero");
                anyhow::ensure!(
                    !matches!(
                        operation,
                        anyremote_text::Operation::Abort { .. }
                            | anyremote_text::Operation::Snapshot
                    ),
                    "use scoped text snapshot/close operations"
                );
                operation.validate()?;
            }
        }
        Ok(())
    }

    /// Log metadata without composition or committed text.
    pub fn diagnostic(&self) -> serde_json::Value {
        match self {
            Self::Apply {
                generation,
                operation,
            } => {
                serde_json::json!({"Apply":{"generation":generation,"operation":operation.diagnostic()}})
            }
            _ => serde_json::json!(self),
        }
    }
}

impl InputCommand {
    /// Metadata-only diagnostic projection, including text operations.
    pub fn diagnostic(&self) -> serde_json::Value {
        match self {
            Self::Text { epoch, command } => {
                serde_json::json!({"Text":{"epoch":epoch,"command":command.diagnostic()}})
            }
            _ => serde_json::json!(self),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyIdentity {
    pub virtual_key: u16,
    pub scan_code: u16,
    pub extended: bool,
}

impl KeyIdentity {
    /// Ctrl and Shift may change the native drop effect during an observed
    /// press. Reject conflicting virtual and physical key identities.
    pub fn is_drag_modifier(self) -> bool {
        matches!(
            (self.virtual_key, self.scan_code, self.extended),
            (0x10 | 0xa0, 0x2a, false)
                | (0x10 | 0xa1, 0x36, false)
                | (0x11 | 0xa2, 0x1d, false)
                | (0x11 | 0xa3, 0x1d, true)
                | (0xa0..=0xa3, 0, false)
                | (0xa3, 0, true)
        )
    }
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum KeyboardEvent {
    KeyboardReset {
        epoch: u64,
    },
    KeyEvent {
        epoch: u64,
        key: KeyIdentity,
        down: bool,
        repeat: bool,
        repeat_count: u16,
        system: bool,
    },
}
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyboardState {
    pub epoch: u64,
    pub synchronized: bool,
    pub pressed: Vec<KeyIdentity>,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Button {
    Left,
    Right,
    Middle,
    X1,
    X2,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum LeaseState {
    Available,
    Held {
        attachment: u64,
    },
    /// Even after disconnect, native cleanup must explicitly confirm completion.
    Releasing {
        attachment: u64,
    },
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSnapshot {
    pub session_id: u64,
    pub attachments: Vec<Attachment>,
    /// Selected input target, independent of whether its input lease is held.
    pub selected_attachment: Option<u64>,
    pub lease: LeaseState,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ErrorCode {
    InvalidRequest,
    StaleAttachment,
    Busy,
    CleanupPending,
    /// Native text cleanup is queued and still within its completion deadline.
    /// Unlike CleanupPending this is progress, not a failed cleanup attempt.
    TextCleanupInProgress,
    NotForeground,
    StaleGeometry,
    InputRejected,
    SourceClosed,
    Codec,
    Platform,
    SessionUnavailable,
    /// The named optional channel has no authorized native route.
    Unavailable,
    StaleSession,
    UnknownLauncher,
    UnknownApp,
}

/// A typed cause. Diagnostic text is for display, never protocol decisions.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Failure {
    pub code: ErrorCode,
    pub message: String,
}

/// The observed foreground result and geometry belong to the same activation
/// request. Neither outcome promises a captured or presented image mapping.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ActivationOutcome {
    Foreground,
    NotForeground,
}

/// Actual native ownership after an operation, not the client's queued intent.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct InputSnapshot {
    pub keyboard: KeyboardState,
    pub buttons: Vec<Button>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum InputOutcome {
    Accepted,
    Rejected { error: Failure },
}

/// Result of an attempted release. `None` at a use site means no cleanup was
/// attempted, so a rejected request may still leave its previous ownership live.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum CleanupResult {
    Complete,
    Pending { error: Failure },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum RetirementReason {
    SourceClosed,
    Failure(Failure),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ServerEvent {
    Launchers {
        request_id: RequestId,
        launchers: Vec<LauncherInfo>,
        /// Supports ReadLauncherIcon and its correlated LauncherIcon reply.
        /// Older v4 hosts omit this flag and must not receive the command.
        #[serde(default, skip_serializing_if = "is_false")]
        launcher_icons: bool,
        /// Supports SearchApplications. Older v4 hosts default to false.
        #[serde(default, skip_serializing_if = "is_false")]
        app_search: bool,
        /// Supports LaunchExecutable. Older v4 hosts default to false.
        #[serde(default, skip_serializing_if = "is_false")]
        launch_by_path: bool,
    },
    ApplicationSearchResults {
        request_id: RequestId,
        /// At most 32 distinct configured/discovered launcher IDs.
        applications: Vec<LauncherInfo>,
        /// More matching applications were omitted from this bounded reply.
        truncated: bool,
    },
    /// Icon of a configured launcher, independent of any running APP/window.
    /// None means no image is available; pixels never exceed 48 by 48.
    LauncherIcon {
        request_id: RequestId,
        launcher_id: String,
        image: Option<WindowBitmap>,
    },
    Apps {
        request_id: RequestId,
        apps: Vec<AppInfo>,
    },
    /// Stable APP identity is available before any window must exist.
    AppLaunched {
        request_id: RequestId,
        app: AppInfo,
        /// Offset of the host's twin workspace relative to client coordinates
        /// (`[0, 0]` for exclusive remote sessions; non-zero for coexisting
        /// console twin virtual monitors).
        #[serde(default, skip_serializing_if = "is_zero_offset")]
        workspace_origin: [i32; 2],
    },
    /// Acknowledges only a normal close request; observe AppExited for termination.
    AppCloseRequested {
        request_id: RequestId,
        app: AppInfo,
    },
    WindowCloseRequested {
        request_id: RequestId,
        attachment: u64,
    },
    CatalogWindowCloseRequested {
        request_id: RequestId,
        window_id: u64,
    },
    AppChanged {
        app: AppInfo,
    },
    AppExited {
        app_id: u64,
        exit_code: Option<u32>,
    },
    WindowsSessionStatus {
        request_id: RequestId,
        status: WindowsSessionInfo,
    },
    /// Acknowledges acceptance. Returning is not proof of completed native return.
    LocalReturnRequested {
        request_id: RequestId,
        status: WindowsSessionInfo,
    },
    WindowsSessionChanged {
        status: WindowsSessionInfo,
    },
    /// Sent after Welcome and whenever native desktop continuity is lost.
    InputDesktopChanged {
        revision: u64,
        state: InputDesktopState,
    },
    /// Ordinary desktop admission resumed for this exact observed revision.
    InputDesktopReady {
        revision: u64,
    },
    /// Single terminal result for a text request, independent of keyboard ACKs.
    /// An outer Err has no trustworthy native post-state; an Ok rejection keeps
    /// the native context so cleanup ownership is not forgotten.
    TextResult {
        request_id: RequestId,
        attachment: u64,
        generation: Option<u64>,
        outcome: Result<anyremote_text::Reply, anyremote_text::Failure>,
        cleanup: Option<CleanupResult>,
    },
    /// Native context observation bound to a host-authorized window. Geometry
    /// belongs to this observation, not necessarily a presented video frame.
    TextContext {
        attachment: u64,
        generation: u64,
        window_id: u64,
        geometry: TextGeometry,
        context: anyremote_text::Context,
    },
    /// Asynchronous text cleanup. Complete retires this generation. Pending
    /// retains native ownership and cannot authorize a new control lease.
    TextState {
        attachment: u64,
        generation: u64,
        cleanup: CleanupResult,
    },
    Welcome {
        version: u32,
        session_id: u64,
        connection_id: u64,
        clipboard_exchange: bool,
        app_audio: bool,
        /// An optional APP downlink profile; unadvertised v4 peers use PCM.
        #[serde(default)]
        app_audio_opus10: bool,
        /// Supports session-wide global speaker audio (`SESSION_AUDIO_ATTACHMENT`
        /// via `StartAppAudio` / `StopAppAudio`) across Window and Full Desktop modes.
        #[serde(default, skip_serializing_if = "is_false")]
        session_audio: bool,
        microphone: bool,
        /// Supports session-scoped demand-driven microphone passthrough (`MicrophoneDemand`,
        /// `StartSessionMicrophone`, `StopSessionMicrophone`, and Opus10 uplink datagrams).
        #[serde(default, skip_serializing_if = "is_false")]
        microphone_session: bool,
        /// Supports SetWindowMode and its correlated WindowModeResult.
        /// Older v4 hosts omit this capability and must not receive the command.
        #[serde(default, skip_serializing_if = "is_false")]
        window_mode_control: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        window_close: bool,
        /// Supports OpenDesktop for a previously authorized ordinary APP.
        #[serde(default, skip_serializing_if = "is_false")]
        desktop_text: bool,
        /// Accepts press-bound destination samples for ordinary mapped windows.
        #[serde(default, skip_serializing_if = "is_false")]
        mapped_pointer_gestures: bool,
        /// Can arrange explicitly attached APP roots without selecting a view.
        #[serde(default, skip_serializing_if = "is_false")]
        mapped_window_layout: bool,
        /// Can reproduce the client's display paths in this exclusive remote session.
        #[serde(default, skip_serializing_if = "is_false")]
        workspace_displays: bool,
        /// Launch requests can wait for the negotiated displays before process creation.
        #[serde(default, skip_serializing_if = "is_false")]
        workspace_launch: bool,
        /// True when the host owns an exclusive remote Windows session rather than
        /// sharing the host's live interactive console desktop.
        #[serde(default, skip_serializing_if = "is_false")]
        exclusive_session: bool,
        /// Supports ListTrayIcons, SetTrayIconWatch, ActivateTrayIcon and TrayIconsChanged.
        #[serde(default, skip_serializing_if = "is_false")]
        tray_icons: bool,
        /// Supports unfocused `InputCommand::Hover` pointer motion on active or
        /// parked attachments without claiming a lease or stealing focus.
        #[serde(default, skip_serializing_if = "is_false")]
        hover_pointer: bool,
        /// Supports `Command::SetCursorWatch` and `ServerEvent::CursorChanged`.
        #[serde(default, skip_serializing_if = "is_false")]
        cursor_shape: bool,
        /// Supports automatic bidirectional lazy clipboard sync (`ARC1` streams).
        #[serde(default, skip_serializing_if = "is_false")]
        clipboard_sync: bool,
        /// Supports `ARX2` per-chunk deflate compression for explicit file and text exchanges.
        #[serde(default, skip_serializing_if = "is_false")]
        transfer_compression: bool,
        /// Supports `Command::SetNotificationWatch`, `ActivateNotification`, and `DismissNotification`.
        #[serde(default, skip_serializing_if = "is_false")]
        notifications: bool,
        /// Supports `Command::SetMediaControlsWatch`, `InvokeMediaControl`, and `ServerEvent::MediaControlsChanged`.
        #[serde(default, skip_serializing_if = "is_false")]
        media_controls: bool,
        /// Supports `Command::SetWindowOcclusion` hints for ultra-low occluded video bitrate/FPS.
        #[serde(default, skip_serializing_if = "is_false")]
        window_occlusion: bool,
        /// Supports `Command::ConfigureVideo` (persistent `ARV2` video streams and codec negotiation).
        #[serde(default, skip_serializing_if = "is_false")]
        video_config: bool,
        /// Supports `Command::StartTrayAudio` for process-loopback audio from
        /// opted-in mapped tray icons even when no window is mapped.
        #[serde(default, skip_serializing_if = "is_false")]
        tray_audio: bool,
        /// Supports native `InputCommand::BeginPointer` and `InputCommand::PointerFrame`
        /// for direct multi-touch (`PT_TOUCH`) and stylus/pen (`PT_PEN`) forwarding.
        #[serde(default, skip_serializing_if = "is_false")]
        pointer_input: bool,
        /// Supports `Command::ReportClientDiagnostics` for mirroring client
        /// decoder/present telemetry into the host diagnostic log.
        #[serde(default, skip_serializing_if = "is_false")]
        client_telemetry: bool,
        /// Supports `Command::IdentifyClient` for recording the client's
        /// hostname in the host's authorized-device registry.
        #[serde(default, skip_serializing_if = "is_false")]
        client_identity: bool,
        /// Ordered downlink video codecs supported by this host (preferred first).
        /// Older hosts omit this and implicitly encode H.264 only.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        video_codecs: Vec<crate::media::VideoCodec>,
        /// Semantic package version of the host (e.g. `"0.1.0"`).
        /// Older v4 hosts omit this field.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host_version: Option<String>,
        /// Build identifier of the host (git commit + UTC build timestamp).
        /// Older v4 hosts omit this field.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host_build: Option<String>,
    },
    /// Remote mouse cursor shape update. `request_id` is present in reply to
    /// `Command::SetCursorWatch` and omitted for subsequent unsolicited updates.
    CursorChanged {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<RequestId>,
        shape: CursorShape,
    },
    TrayIcons {
        request_id: RequestId,
        icons: Vec<TrayIconInfo>,
    },
    TrayIconsChanged {
        icons: Vec<TrayIconInfo>,
    },
    TrayIconActivated {
        request_id: RequestId,
        icon_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        anchor: Option<[i32; 2]>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        popup_window_id: Option<u64>,
    },
    /// Acknowledges `Command::SetNotificationWatch`.
    NotificationWatchSet {
        request_id: RequestId,
        enabled: bool,
        available: bool,
    },
    /// Unsolicited new remote Toast notification while watching.
    NotificationPosted {
        notification: SystemNotification,
    },
    /// Unsolicited removal of a previously posted remote Toast notification.
    NotificationRemoved {
        notification_id: u32,
    },
    /// Acknowledges `Command::ActivateNotification`, optionally naming the
    /// already-live window activated on the remote desktop.
    NotificationActivated {
        request_id: RequestId,
        notification_id: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        window_id: Option<u64>,
    },
    /// Acknowledges `Command::DismissNotification`.
    NotificationDismissed {
        request_id: RequestId,
        notification_id: u32,
    },
    /// Acknowledges `Command::SetMediaControlsWatch` with the current snapshot.
    MediaControlsWatchSet {
        request_id: RequestId,
        enabled: bool,
        available: bool,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        controls: Vec<WindowMediaControls>,
    },
    /// Unsolicited full snapshot of remote windows currently exposing SMTC controls.
    MediaControlsChanged {
        controls: Vec<WindowMediaControls>,
    },
    /// Acknowledges `Command::InvokeMediaControl`.
    MediaControlInvoked {
        request_id: RequestId,
        window_id: u64,
        action: MediaControlAction,
    },
    Windows {
        request_id: RequestId,
        windows: Vec<WindowInfo>,
    },
    WindowAsset {
        request_id: RequestId,
        window_id: u64,
        asset: WindowAsset,
    },
    /// The corresponding cached asset may be stale. Carries no image or progress value.
    WindowAssetChanged {
        window_id: u64,
        kind: WindowAssetKind,
    },
    /// The explicitly configured virtual microphone render endpoint is open.
    MicrophoneStarted {
        request_id: RequestId,
        attachment: u64,
        generation: u64,
    },
    MicrophoneStopped {
        request_id: Option<RequestId>,
        attachment: u64,
        generation: u64,
        reason: Option<Failure>,
    },
    /// Host notification that a remote application opened (`active = true`) or
    /// closed (`active = false`) the session's virtual microphone (`AUDIO_INPUT`).
    MicrophoneDemand {
        active: bool,
    },
    /// Session-scoped microphone uplink is open and accepting `SESSION_MICROPHONE_ATTACHMENT` audio.
    SessionMicrophoneStarted {
        request_id: RequestId,
        generation: u64,
        #[serde(default, skip_serializing_if = "crate::audio::AudioProfile::is_pcm")]
        profile: crate::audio::AudioProfile,
    },
    /// Session-scoped microphone uplink stopped (correlated or unsolicited).
    SessionMicrophoneStopped {
        request_id: Option<RequestId>,
        generation: u64,
        reason: Option<Failure>,
    },
    /// The authorized process capture and the selected encoder are ready.
    AppAudioStarted {
        request_id: RequestId,
        attachment: u64,
        generation: u64,
        #[serde(default, skip_serializing_if = "crate::audio::AudioProfile::is_pcm")]
        profile: crate::audio::AudioProfile,
    },
    /// A requested stop is correlated. Source loss/revocation stops unsolicited.
    AppAudioStopped {
        request_id: Option<RequestId>,
        attachment: u64,
        generation: u64,
        reason: Option<Failure>,
    },
    Displays {
        request_id: RequestId,
        displays: Vec<DisplayInfo>,
    },
    DisplaysChanged {
        displays: Vec<DisplayInfo>,
    },
    Attached {
        request_id: RequestId,
        attachment: Attachment,
        view: ViewInfo,
        selected: bool,
    },
    ViewSelected {
        request_id: RequestId,
        attachment: u64,
    },
    /// Authoritative selection loss/change without retiring any video view.
    ViewSelectionChanged {
        selected_attachment: Option<u64>,
    },
    /// The requested attachment is logically retired even when cleanup is
    /// pending. A pending result must not authorize an automatic replacement.
    Detached {
        request_id: RequestId,
        attachment: u64,
        cleanup: CleanupResult,
    },
    Activation {
        request_id: RequestId,
        attachment: u64,
        outcome: ActivationOutcome,
        window: WindowInfo,
    },
    Resized {
        request_id: RequestId,
        attachment: u64,
        size: [u32; 2],
    },
    /// Measured source client extent and scale after a viewport request.
    /// Only presented frames at or above the mapping floor in this attachment
    /// carry the resulting geometry. A control reply alone cannot resume input.
    WindowViewport {
        request_id: RequestId,
        attachment: u64,
        size: [u32; 2],
        window_dpi: u32,
        monitor_dpi: u32,
        mode: WindowViewportMode,
        min_mapping_id: u64,
        /// Offset of the host's twin workspace relative to client coordinates
        /// (`[0, 0]` for exclusive remote sessions; non-zero for coexisting
        /// console twin virtual monitors).
        #[serde(default, skip_serializing_if = "is_zero_offset")]
        workspace_origin: [i32; 2],
    },
    /// Measured remote client rectangles and native front-to-back order.
    MappedWindowLayout {
        request_id: RequestId,
        generation: u64,
        anchor: u64,
        windows: Vec<MappedWindowLayoutEntry>,
        /// Offset of the host's twin workspace relative to client coordinates.
        #[serde(default, skip_serializing_if = "is_zero_offset")]
        workspace_origin: [i32; 2],
    },
    /// Observed native show state for the matching intent. This does not prove
    /// activation, a presented frame, input readiness or placement restoration.
    WindowModeResult {
        request_id: RequestId,
        attachment: u64,
        generation: u64,
        mode: WindowMode,
    },
    WindowHitTest {
        request_id: RequestId,
        attachment: u64,
        mapping_id: u64,
        window_id: u64,
        point: [i32; 2],
        hit: WindowHit,
        /// Present only for an eligible source-owned Client hit, which may be
        /// on a child in the root's GUI thread. It does not classify that child
        /// as native caption or resize chrome.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        supports_root_drag: bool,
        /// For this press the Host can accept the physical left UP on the input
        /// stream behind previously submitted movement, before replying to it.
        /// The Host still validates the native destination before delivery.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        supports_ordered_release: bool,
        /// Accept the physical landing on subsequent tagged motion and left UP
        /// for this press. This offer grants no input on another attachment.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        supports_source_landing: bool,
        /// Previously acknowledged mapped-window layout whose members can be
        /// reported as landings for this press. Input ownership stays on the
        /// source. Omission limits source-landing samples to the source or gap.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        layout_generation: Option<u64>,
        /// Route a named destination through its own live attachment and presented frame.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        presented_landings: bool,
        /// Accepted Ctrl/Shift transitions retain this press and its ordered
        /// pointer route. Older Hosts end their observation on any key input.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        preserves_drag_modifiers: bool,
        /// True when the probed pixel sits on a caption or system-menu surface
        /// (including XAML Islands custom title bars hosted in a child HWND).
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        caption_menu: bool,
    },
    KeyframeRequested {
        request_id: RequestId,
        attachment: u64,
    },
    /// Acknowledges `Command::SetWindowOcclusion`.
    WindowOcclusionSet {
        request_id: RequestId,
    },
    /// Acknowledges `Command::ConfigureVideo` with the active downlink settings.
    VideoConfigured {
        request_id: RequestId,
        codec: crate::media::VideoCodec,
        #[serde(default, skip_serializing_if = "is_false")]
        persistent_stream: bool,
    },
    /// Acknowledges `Command::ReportClientDiagnostics`.
    ClientDiagnosticsRecorded {
        request_id: RequestId,
    },
    /// Acknowledges `Command::IdentifyClient`.
    ClientIdentified {
        request_id: RequestId,
    },
    Status {
        request_id: RequestId,
        status: SessionSnapshot,
    },
    /// The single terminal reply for every input request, including preflight
    /// rejection. `state=None` means no owned attachment could be inspected;
    /// it must never update a different or newly attached target.
    InputResult {
        request_id: RequestId,
        attachment: u64,
        sequence: Option<u64>,
        outcome: InputOutcome,
        state: Option<InputSnapshot>,
        cleanup: Option<CleanupResult>,
    },
    /// Unsolicited ownership observation. This cannot acknowledge a keyboard
    /// sequence or reopen the sender's reset barrier.
    InputState {
        attachment: u64,
        state: InputSnapshot,
        cleanup: Option<CleanupResult>,
        /// Highest mapping published before completed cleanup. Automatic resume
        /// must first present a strictly newer mapping. `Some(0)` means no frame
        /// was published yet; `None` provides no automatic-resume permission.
        resume_after_mapping: Option<u64>,
    },
    /// Unsolicited logical retirement, independently of native cleanup success.
    AttachmentRetired {
        attachment: u64,
        reason: RetirementReason,
        cleanup: CleanupResult,
        /// Set when `attachment` closed (`SourceClosed`) mid-drag while this
        /// accepted DOWN (`RequestId`) remains actively owned on the host
        /// under the same keyboard epoch (e.g. a single-tab browser window
        /// merging into a same-thread sibling tab strip before physical UP).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        retained_press: Option<RequestId>,
    },
    WindowOpened {
        window: WindowInfo,
    },
    WindowChanged {
        window: WindowInfo,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        root_translation: Option<RootTranslation>,
    },
    /// A subsequent Shell attention hint for an already announced window.
    /// Nonpersistent: no flash count, duration, clear operation or replay state.
    WindowAttention {
        window_id: u64,
    },
    WindowClosed {
        window_id: u64,
    },
    /// Last admitted window of this APP lifetime closed; the connection stays live.
    AppClosed {
        app_id: u64,
    },
    Mapping {
        attachment: u64,
        mapping_id: u64,
        mapping: crate::media::ViewMapping,
        size: [u32; 2],
        /// Identifies the opted-in hit test while its original left press and
        /// the exact root's native move loop still own this translation.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        root_drag: Option<RequestId>,
        /// Identifies the opted-in hit test while its original left press and
        /// the exact root's native resize loop own this window mapping. Mutually
        /// exclusive with `root_drag`; never present on a desktop mapping.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        root_resize: Option<RequestId>,
    },
    Lease {
        lease: LeaseState,
    },
    Error {
        request_id: RequestId,
        attachment: Option<u64>,
        error: Failure,
    },
    /// An asynchronous failure, unrelated to completion of a request.
    Fault {
        attachment: Option<u64>,
        error: Failure,
    },
}

impl ServerEvent {
    /// Correlation is structural. Pushes cannot masquerade as request replies.
    pub fn request_id(&self) -> Option<RequestId> {
        match self {
            Self::Launchers { request_id, .. }
            | Self::ApplicationSearchResults { request_id, .. }
            | Self::LauncherIcon { request_id, .. }
            | Self::Apps { request_id, .. }
            | Self::AppLaunched { request_id, .. }
            | Self::WindowCloseRequested { request_id, .. }
            | Self::CatalogWindowCloseRequested { request_id, .. }
            | Self::AppCloseRequested { request_id, .. }
            | Self::WindowsSessionStatus { request_id, .. }
            | Self::LocalReturnRequested { request_id, .. }
            | Self::Windows { request_id, .. }
            | Self::WindowAsset { request_id, .. }
            | Self::AppAudioStarted { request_id, .. }
            | Self::MicrophoneStarted { request_id, .. }
            | Self::SessionMicrophoneStarted { request_id, .. }
            | Self::Displays { request_id, .. }
            | Self::Attached { request_id, .. }
            | Self::ViewSelected { request_id, .. }
            | Self::Detached { request_id, .. }
            | Self::Activation { request_id, .. }
            | Self::Resized { request_id, .. }
            | Self::WindowViewport { request_id, .. }
            | Self::WindowModeResult { request_id, .. }
            | Self::MappedWindowLayout { request_id, .. }
            | Self::WindowHitTest { request_id, .. }
            | Self::KeyframeRequested { request_id, .. }
            | Self::WindowOcclusionSet { request_id }
            | Self::VideoConfigured { request_id, .. }
            | Self::ClientDiagnosticsRecorded { request_id }
            | Self::ClientIdentified { request_id }
            | Self::TrayIcons { request_id, .. }
            | Self::TrayIconActivated { request_id, .. }
            | Self::NotificationWatchSet { request_id, .. }
            | Self::NotificationActivated { request_id, .. }
            | Self::NotificationDismissed { request_id, .. }
            | Self::MediaControlsWatchSet { request_id, .. }
            | Self::MediaControlInvoked { request_id, .. }
            | Self::Status { request_id, .. }
            | Self::InputResult { request_id, .. }
            | Self::TextResult { request_id, .. }
            | Self::Error { request_id, .. } => Some(*request_id),
            Self::AppAudioStopped { request_id, .. }
            | Self::MicrophoneStopped { request_id, .. }
            | Self::SessionMicrophoneStopped { request_id, .. }
            | Self::CursorChanged { request_id, .. } => *request_id,
            Self::Welcome { .. }
            | Self::AppChanged { .. }
            | Self::AppExited { .. }
            | Self::WindowsSessionChanged { .. }
            | Self::InputDesktopChanged { .. }
            | Self::InputDesktopReady { .. }
            | Self::DisplaysChanged { .. }
            | Self::TrayIconsChanged { .. }
            | Self::NotificationPosted { .. }
            | Self::NotificationRemoved { .. }
            | Self::MediaControlsChanged { .. }
            | Self::MicrophoneDemand { .. }
            | Self::InputState { .. }
            | Self::TextContext { .. }
            | Self::TextState { .. }
            | Self::AttachmentRetired { .. }
            | Self::WindowOpened { .. }
            | Self::WindowAssetChanged { .. }
            | Self::ViewSelectionChanged { .. }
            | Self::WindowChanged { .. }
            | Self::WindowAttention { .. }
            | Self::WindowClosed { .. }
            | Self::AppClosed { .. }
            | Self::Mapping { .. }
            | Self::Lease { .. }
            | Self::Fault { .. } => None,
        }
    }

    /// Safe default protocol logging: omit native document excerpts and text
    /// payloads while preserving identity, outcome and position metadata.
    pub fn diagnostic(&self) -> serde_json::Value {
        if let Self::LauncherIcon {
            request_id,
            launcher_id,
            image,
        } = self
        {
            return serde_json::json!({"LauncherIcon":{
                "request_id":request_id,"launcher_id":launcher_id,"available":image.is_some()
            }});
        }
        if let Self::TrayIcons { request_id, icons } = self {
            return serde_json::json!({"TrayIcons":{
                "request_id":request_id,"count":icons.len()
            }});
        }
        if let Self::TrayIconsChanged { icons } = self {
            return serde_json::json!({"TrayIconsChanged":{"count":icons.len()}});
        }
        if let Self::NotificationPosted { notification } = self {
            return serde_json::json!({"NotificationPosted":{
                "notification_id":notification.notification_id,
                "app_name":notification.app_name,
                "has_icon":notification.icon_png.is_some(),
            }});
        }
        if let Self::CursorChanged { request_id, shape } = self {
            let kind = match shape {
                CursorShape::Standard(s) => format!("{s:?}"),
                CursorShape::Hidden => "Hidden".into(),
                CursorShape::Custom { size, .. } => format!("Custom({}x{})", size[0], size[1]),
            };
            return serde_json::json!({"CursorChanged":{"request_id":request_id,"kind":kind}});
        }
        if let Self::WindowAsset {
            request_id,
            window_id,
            asset,
        } = self
        {
            return serde_json::json!({"WindowAsset":{
                "request_id":request_id,"window_id":window_id,"kind":asset.kind(),
                "available":!matches!(asset, WindowAsset::Unavailable(_))
            }});
        }
        let mut value = serde_json::json!(self);
        match self {
            Self::TextResult {
                outcome: Ok(reply), ..
            } => value["TextResult"]["outcome"]["Ok"] = reply.diagnostic(),
            Self::TextContext { context, .. } => {
                value["TextContext"]["context"] = context.diagnostic()
            }
            _ => {}
        }
        value
    }
}
