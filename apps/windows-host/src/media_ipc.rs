//! Private parent/worker protocol. Window lifetime and input authority stay in the parent.
use anyhow::{Result, ensure};
use anyremote_session::{
    Attachment, Geometry,
    media::{MAX_FRAME_BYTES, VideoFrame, VideoHeader},
};
use anyremote_windows_control::{DisplayObservation, DisplaySnapshot, WindowSnapshot};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::io::{Read, Write};

const MAX_METADATA: usize = 64 * 1024;
/// Shared bounded command channel depth between `MediaProcess` and `media_worker`.
pub(crate) const COMMAND_CAPACITY: usize = 32;

#[cfg(test)]
#[path = "media_ipc_tests.rs"]
mod tests;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SurfaceSpec {
    pub window_id: u64,
    pub hwnd: u64,
    pub pid: u32,
    pub thread_id: u32,
    pub geometry: Geometry,
    pub dpi: u32,
    pub visible: bool,
    pub enabled: bool,
    pub minimized: bool,
    pub foreground: bool,
}

impl SurfaceSpec {
    pub fn from_snapshot(snapshot: &WindowSnapshot) -> Self {
        Self {
            window_id: snapshot.id.value(),
            hwnd: snapshot.hwnd.0 as u64,
            pid: snapshot.pid,
            thread_id: snapshot.thread_id,
            geometry: crate::window_stream::geometry(snapshot, [0, 0]),
            dpi: snapshot.dpi,
            visible: snapshot.visible,
            enabled: snapshot.enabled,
            minimized: snapshot.minimized,
            foreground: snapshot.foreground,
        }
    }

    /// Local tracker revisions cannot be compared across processes. The parent
    /// independently revalidates its retained identities before publishing pixels.
    pub fn matches_native(&self, snapshot: &WindowSnapshot) -> bool {
        let other = Self::from_snapshot(snapshot);
        self.hwnd == other.hwnd
            && self.pid == other.pid
            && self.thread_id == other.thread_id
            && self.geometry.window == other.geometry.window
            && self.geometry.client == other.geometry.client
            && self.dpi == other.dpi
            && self.visible == other.visible
            && self.enabled == other.enabled
            && self.minimized == other.minimized
            && self.foreground == other.foreground
    }

    /// Passive views may translate continuously across the desktop (for example,
    /// a live torn-off tab window being dragged). Match identity, dimensions,
    /// client-to-window inset, DPI, and visibility without rejecting pure `(x, y)`
    /// movement or foreground transitions.
    pub fn matches_native_layout(&self, snapshot: &WindowSnapshot) -> bool {
        let other = Self::from_snapshot(snapshot);
        self.same_native_layout(&other)
    }

    pub fn same_layout_as(&self, other: &Self) -> bool {
        self.window_id == other.window_id && self.same_native_layout(other)
    }

    fn same_native_layout(&self, other: &Self) -> bool {
        let rect_size = |r: [i32; 4]| (r[2].saturating_sub(r[0]), r[3].saturating_sub(r[1]));
        let client_inset = |w: [i32; 4], c: [i32; 4]| {
            (
                c[0].saturating_sub(w[0]),
                c[1].saturating_sub(w[1]),
                w[2].saturating_sub(c[2]),
                w[3].saturating_sub(c[3]),
            )
        };
        self.hwnd == other.hwnd
            && self.pid == other.pid
            && self.thread_id == other.thread_id
            && rect_size(self.geometry.window) == rect_size(other.geometry.window)
            && rect_size(self.geometry.client) == rect_size(other.geometry.client)
            && client_inset(self.geometry.window, self.geometry.client)
                == client_inset(other.geometry.window, other.geometry.client)
            && self.dpi == other.dpi
            && self.visible == other.visible
            && self.enabled == other.enabled
            && self.minimized == other.minimized
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SceneSpec {
    pub identity: Attachment,
    pub revision: u64,
    /// Carries the most recent explicit pixel invalidation through coalesced
    /// scene updates. Other metadata changes can retain a static WGC surface.
    pub capture_epoch: u64,
    pub source: SceneSource,
}

/// Host-side video capture/encode quality tier for a mapped window attachment.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum VideoTier {
    /// Focused / active view (or drag-boosted sibling): full 60 FPS & high bitrate.
    #[default]
    Active,
    /// Unfocused but visible view on the client desktop: 12 FPS & moderate bitrate.
    Background,
    /// Completely occluded (or minimized) on the client desktop: ultra-low 2 FPS
    /// and minimal bitrate so live thumbnails stay fresh at negligible cost.
    Occluded,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum SceneSource {
    /// Authorized family in top-to-bottom order, including currently hidden members.
    WindowFamily {
        surfaces: Vec<SurfaceSpec>,
        drag_visual: Option<DragVisualSpec>,
        #[serde(default)]
        allow_translation: bool,
        #[serde(default)]
        preserve_alpha: bool,
        #[serde(default)]
        video_tier: VideoTier,
    },
    Monitor {
        spec: MonitorSpec,
    },
}

/// Input-authorized native feedback, scoped to one press in this attachment.
/// Its pixels do not extend the mapped canvas or participate in hit testing.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct DragVisualSpec {
    #[serde(default)]
    pub detached: Option<u64>,
    pub press: u64,
    pub hwnd: u64,
    pub pid: u32,
    pub thread_id: u32,
}

/// Native facts are compared across processes; tracker identities are not.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct MonitorSpec {
    pub display_id: u64,
    pub revision: u64,
    pub device_name: String,
    pub bounds: [i32; 4],
    pub virtual_bounds: [i32; 4],
    pub dpi: [u32; 2],
    pub primary: bool,
}

impl MonitorSpec {
    pub fn from_snapshot(snapshot: &DisplaySnapshot) -> Self {
        let rect = |r: anyremote_windows_control::Rect| [r.left, r.top, r.right, r.bottom];
        Self {
            display_id: snapshot.id.value(),
            revision: snapshot.revision,
            device_name: snapshot.device_name.clone(),
            bounds: rect(snapshot.bounds),
            virtual_bounds: rect(snapshot.virtual_bounds),
            dpi: snapshot.dpi,
            primary: snapshot.primary,
        }
    }

    pub fn matches_native(&self, observation: &DisplayObservation) -> bool {
        let rect = |r: anyremote_windows_control::Rect| [r.left, r.top, r.right, r.bottom];
        self.device_name == observation.device_name
            && self.bounds == rect(observation.bounds)
            && self.virtual_bounds == rect(observation.virtual_bounds)
            && self.dpi == observation.dpi
            && self.primary == observation.primary
    }

    pub fn mapping(&self) -> Result<anyremote_session::media::ViewMapping> {
        ensure!(
            self.dpi[0] != 0 && self.dpi[0] == self.dpi[1],
            "unsupported display DPI axes"
        );
        Ok(anyremote_session::media::ViewMapping::Desktop {
            display_id: self.display_id,
            revision: self.revision,
            bounds: self.bounds,
            dpi: self.dpi[0],
        })
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) enum Command {
    Configure {
        operation: u64,
        scene: Option<SceneSpec>,
    },
    Credit {
        attachment: u64,
        delivered: bool,
    },
    Keyframe {
        attachment: u64,
    },
    /// Request one fresh delta frame (without forcing an IDR) so a static
    /// window advances its `mapping_id` barrier for input synchronization.
    RefreshFrame {
        attachment: u64,
    },
    /// Transport congestion-adaptive bitrate percentage (`15..=100`).
    SetBitrateScale {
        scale_pct: u8,
    },
    /// Negotiated downlink video codec (`H264` or `Hevc`).
    SetVideoCodec {
        codec: anyremote_session::media::VideoCodec,
    },
    Shutdown {
        operation: u64,
    },
}

#[derive(Debug)]
pub(crate) enum Event {
    Feedback(u64, anyremote_session::drag_feedback::Packet),
    Ready,
    Busy {
        active: bool,
    },
    Applied {
        /// Processing has settled. An Invalidated event for this scene means
        /// native facts changed; the child waits for a new scene without pixels.
        operation: u64,
    },
    Frame {
        revision: u64,
        frame: Box<VideoFrame>,
    },
    Encoding {
        attachment: u64,
    },
    Encoded {
        attachment: u64,
    },
    Invalidated {
        attachment: u64,
        revision: u64,
    },
    Failed {
        message: String,
    },
}

#[derive(Serialize, Deserialize)]
enum EventHeader {
    Feedback {
        revision: u64,
        header: anyremote_session::drag_feedback::Header,
        len: u32,
    },
    Ready,
    Busy {
        active: bool,
    },
    Applied {
        operation: u64,
    },
    Frame {
        revision: u64,
        header: VideoHeader,
        h264: u32,
        alpha: u32,
    },
    Encoding {
        attachment: u64,
    },
    Encoded {
        attachment: u64,
    },
    Invalidated {
        attachment: u64,
        revision: u64,
    },
    Failed {
        message: String,
    },
}

fn write_json(writer: &mut impl Write, value: &impl Serialize) -> Result<()> {
    let bytes = serde_json::to_vec(value)?;
    ensure!(
        bytes.len() <= MAX_METADATA,
        "media IPC metadata exceeds limit"
    );
    writer.write_all(&(bytes.len() as u32).to_le_bytes())?;
    writer.write_all(&bytes)?;
    Ok(())
}

fn read_json<T: DeserializeOwned>(reader: &mut impl Read) -> Result<T> {
    let mut length = [0; 4];
    reader.read_exact(&mut length)?;
    let length = u32::from_le_bytes(length) as usize;
    ensure!(
        length > 0 && length <= MAX_METADATA,
        "invalid media IPC metadata length"
    );
    let mut bytes = vec![0; length];
    reader.read_exact(&mut bytes)?;
    Ok(serde_json::from_slice(&bytes)?)
}

pub(crate) fn write_command(writer: &mut impl Write, command: &Command) -> Result<()> {
    write_json(writer, command)?;
    writer.flush()?;
    Ok(())
}

pub(crate) fn read_command(reader: &mut impl Read) -> Result<Command> {
    read_json(reader)
}

pub(crate) fn write_event(writer: &mut impl Write, event: &Event) -> Result<()> {
    let header = match event {
        Event::Feedback(revision, p) => {
            p.check_wire(p.compressed.len())?;
            EventHeader::Feedback {
                revision: *revision,
                header: p.header,
                len: p.compressed.len() as u32,
            }
        }
        Event::Ready => EventHeader::Ready,
        Event::Busy { active } => EventHeader::Busy { active: *active },
        Event::Applied { operation } => EventHeader::Applied {
            operation: *operation,
        },
        Event::Frame { revision, frame } => {
            frame.validate()?;
            EventHeader::Frame {
                revision: *revision,
                header: frame.header.clone(),
                h264: frame.h264.len() as u32,
                alpha: frame.alpha.as_ref().map_or(0, Vec::len) as u32,
            }
        }
        Event::Encoding { attachment } => EventHeader::Encoding {
            attachment: *attachment,
        },
        Event::Encoded { attachment } => EventHeader::Encoded {
            attachment: *attachment,
        },
        Event::Invalidated {
            attachment,
            revision,
        } => EventHeader::Invalidated {
            attachment: *attachment,
            revision: *revision,
        },
        Event::Failed { message } => EventHeader::Failed {
            message: message.clone(),
        },
    };
    write_json(writer, &header)?;
    if let Event::Feedback(_, p) = event {
        writer.write_all(&p.compressed)?;
    }
    if let Event::Frame { frame, .. } = event {
        writer.write_all(&frame.h264)?;
        if let Some(alpha) = &frame.alpha {
            writer.write_all(alpha)?;
        }
    }
    writer.flush()?;
    Ok(())
}

pub(crate) fn read_event(reader: &mut impl Read) -> Result<Event> {
    Ok(match read_json(reader)? {
        EventHeader::Feedback {
            revision,
            header,
            len,
        } => {
            anyremote_session::drag_feedback::check_wire(header, len as usize)?;
            let mut data = vec![0; len as usize];
            reader.read_exact(&mut data)?;
            Event::Feedback(
                revision,
                anyremote_session::drag_feedback::Packet {
                    header,
                    compressed: data.into(),
                },
            )
        }
        EventHeader::Ready => Event::Ready,
        EventHeader::Busy { active } => Event::Busy { active },
        EventHeader::Applied { operation } => Event::Applied { operation },
        EventHeader::Encoding { attachment } => Event::Encoding { attachment },
        EventHeader::Encoded { attachment } => Event::Encoded { attachment },
        EventHeader::Invalidated {
            attachment,
            revision,
        } => Event::Invalidated {
            attachment,
            revision,
        },
        EventHeader::Failed { message } => Event::Failed { message },
        EventHeader::Frame {
            revision,
            header,
            h264,
            alpha,
        } => {
            header.validate()?;
            let (h264, alpha) = (h264 as usize, alpha as usize);
            ensure!(
                h264 > 0 && h264 <= MAX_FRAME_BYTES && alpha <= MAX_FRAME_BYTES - h264,
                "media IPC frame exceeds limit"
            );
            ensure!(
                alpha == 0 || alpha as u64 == u64::from(header.size[0]) * u64::from(header.size[1]),
                "media IPC alpha layout mismatch"
            );
            let mut bytes = vec![0; h264];
            reader.read_exact(&mut bytes)?;
            let alpha = if alpha == 0 {
                None
            } else {
                let mut bytes = vec![0; alpha];
                reader.read_exact(&mut bytes)?;
                Some(bytes)
            };
            let frame = VideoFrame {
                header,
                h264: bytes,
                alpha,
            };
            frame.validate()?;
            Event::Frame {
                revision,
                frame: Box::new(frame),
            }
        }
    })
}
