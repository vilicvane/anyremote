//! Live multi-monitor and mixed Per-Monitor DPI workspace displays backed by
//! native Windows `MS-RDPEDISP` over the `AnyRemoteServer` run-scoped named pipe.

use super::{MAX_PATHS, twin::twin_scale_percent, wide};
use crate::{
    loopback_rdp::DisplayMonitorSpec,
    windows_session::{Authority, DisplayEpochEnded, DisplayGrant, RemoteDisplayBackend},
};
use anyhow::{Context, Result, bail, ensure};
use anyremote_session::WorkspaceMonitor;
use anyremote_windows_control::{DisplaySnapshot, DisplayTracker, Rect};
use serde::{Deserialize, Serialize};
use windows::{
    Win32::{
        Foundation::{
            CloseHandle, GENERIC_READ, GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE, RECT,
        },
        Storage::FileSystem::{
            CreateFileW, FILE_ATTRIBUTE_NORMAL, OPEN_EXISTING, ReadFile, SECURITY_IDENTIFICATION,
            SECURITY_SQOS_PRESENT, WriteFile,
        },
        UI::WindowsAndMessaging::{SPI_SETWORKAREA, SystemParametersInfoW},
    },
    core::PCWSTR,
};

use std::time::{Duration, Instant};

const LAYOUT_RESUBMIT_AFTER: Duration = Duration::from_secs(2);

pub(crate) const MAX_DISPLAY_PIPE_PACKET_BYTES: usize = 32 * 1024;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct DisplayPipeRequest {
    pub(crate) monitors: Vec<DisplayMonitorSpec>,
    #[serde(default)]
    pub(crate) cleanup: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct DisplayPipeReply {
    pub(crate) ok: bool,
    pub(crate) error: Option<String>,
    #[serde(default)]
    pub(crate) epoch_ended: bool,
}

struct PipeHandle(HANDLE);
impl Drop for PipeHandle {
    fn drop(&mut self) {
        // SAFETY: closes owned named-pipe handle once.
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

struct SavedWorkArea {
    device_name: String,
    bounds: Rect,
    original: Rect,
    applied: Rect,
}

impl SavedWorkArea {
    fn owns(&self, device_name: &str, (bounds, work): (Rect, Rect)) -> bool {
        self.device_name == device_name && self.bounds == bounds && self.applied == work
    }
}

pub(crate) struct RdpTwinDisplays {
    pub(crate) connection: u64,
    grant: DisplayGrant,
    display_pipe: String,
    tracker: DisplayTracker,
    last: Vec<DisplayMonitorSpec>,
    last_submitted_at: Option<Instant>,
    resubmitted: bool,
    confirmed: Option<Vec<WorkspaceMonitor>>,
    work: Vec<SavedWorkArea>,
}

fn snapshot_to_spec(snap: &DisplaySnapshot) -> DisplayMonitorSpec {
    DisplayMonitorSpec {
        left: snap.bounds.left,
        top: snap.bounds.top,
        width: snap.bounds.width() & !1,
        height: snap.bounds.height(),
        scale_percent: twin_scale_percent(snap.dpi[0]),
        primary: snap.primary,
    }
}

fn workspace_to_specs(monitors: &[WorkspaceMonitor]) -> Result<Vec<DisplayMonitorSpec>> {
    ensure!(
        !monitors.is_empty() && monitors.len() <= MAX_PATHS,
        "client monitor count ({}) outside supported range (1..={MAX_PATHS})",
        monitors.len()
    );
    let primary_idx = monitors
        .iter()
        .position(|m| m.bounds[0] == 0 && m.bounds[1] == 0)
        .unwrap_or(0);
    let raw: Vec<DisplayMonitorSpec> = monitors
        .iter()
        .enumerate()
        .map(|(idx, m)| {
            let [l, t, r, b] = m.bounds;
            DisplayMonitorSpec {
                left: l,
                top: t,
                width: (r - l) as u32,
                height: (b - t) as u32,
                scale_percent: twin_scale_percent(m.dpi),
                primary: idx == primary_idx,
            }
        })
        .collect();
    Ok(DisplayMonitorSpec::normalize_layout(&raw)?)
}

fn monitor_work(snapshot: &DisplaySnapshot) -> Result<(Rect, Rect)> {
    let area = crate::native::WorkArea::for_display(snapshot)?;
    Ok((area.bounds, area.work))
}

fn set_work(area: Rect) -> Result<()> {
    let mut rect = RECT {
        left: area.left,
        top: area.top,
        right: area.right,
        bottom: area.bottom,
    };
    // SAFETY: SPI_SETWORKAREA targets the verified monitor containing this physical RECT.
    unsafe {
        SystemParametersInfoW(
            SPI_SETWORKAREA,
            0,
            Some((&raw mut rect).cast()),
            Default::default(),
        )?
    };
    Ok(())
}

fn read_exact_handle(handle: HANDLE, mut buf: &mut [u8]) -> Result<()> {
    while !buf.is_empty() {
        let mut n = 0u32;
        // SAFETY: reads into valid caller-owned slice from open pipe handle.
        unsafe { ReadFile(handle, Some(buf), Some(&mut n), None) }
            .context("read display control pipe")?;
        ensure!(n > 0, "display control pipe closed unexpectedly");
        buf = &mut buf[n as usize..];
    }
    Ok(())
}

fn write_all_handle(handle: HANDLE, mut buf: &[u8]) -> Result<()> {
    while !buf.is_empty() {
        let mut n = 0u32;
        // SAFETY: writes valid caller-owned bytes to open pipe handle.
        unsafe { WriteFile(handle, Some(buf), Some(&mut n), None) }
            .context("write display control pipe")?;
        ensure!(n > 0, "display control pipe wrote 0 bytes");
        buf = &buf[n as usize..];
    }
    Ok(())
}

fn submit_display_layout(
    pipe_path: &str,
    monitors: &[DisplayMonitorSpec],
    cleanup: bool,
) -> Result<()> {
    let path = wide(pipe_path);
    // SAFETY: opens run-scoped service display control pipe with identification impersonation.
    let raw = match unsafe {
        CreateFileW(
            PCWSTR(path.as_ptr()),
            (GENERIC_READ | GENERIC_WRITE).0,
            Default::default(),
            None,
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION,
            None,
        )
    } {
        Ok(handle) => handle,
        Err(_) if cleanup => return Err(DisplayEpochEnded.into()),
        Err(err) => {
            return Err(err).with_context(|| format!("open loopback RDP display pipe {pipe_path}"));
        }
    };
    ensure!(raw != INVALID_HANDLE_VALUE, "invalid display pipe handle");
    let handle = PipeHandle(raw);

    let payload = serde_json::to_vec(&DisplayPipeRequest {
        monitors: monitors.to_vec(),
        cleanup,
    })?;
    ensure!(
        payload.len() <= MAX_DISPLAY_PIPE_PACKET_BYTES,
        "display control request exceeds limit"
    );
    let len_prefix = (payload.len() as u32).to_le_bytes();
    let io_res = (|| -> Result<DisplayPipeReply> {
        write_all_handle(handle.0, &len_prefix)?;
        write_all_handle(handle.0, &payload)?;

        let mut reply_len_buf = [0u8; 4];
        read_exact_handle(handle.0, &mut reply_len_buf)?;
        let reply_len = u32::from_le_bytes(reply_len_buf) as usize;
        ensure!(
            reply_len > 0 && reply_len <= MAX_DISPLAY_PIPE_PACKET_BYTES,
            "invalid display control reply length {reply_len}"
        );
        let mut reply_bytes = vec![0u8; reply_len];
        read_exact_handle(handle.0, &mut reply_bytes)?;
        serde_json::from_slice(&reply_bytes).context("parse display control reply")
    })();
    let reply = match io_res {
        Ok(reply) => reply,
        Err(_) if cleanup => return Err(DisplayEpochEnded.into()),
        Err(err) => return Err(err),
    };
    if !reply.ok {
        if reply.epoch_ended {
            return Err(DisplayEpochEnded.into());
        }
        bail!(
            "{}",
            reply
                .error
                .unwrap_or_else(|| "MS-RDPEDISP display layout update rejected".to_owned())
        );
    }
    Ok(())
}

impl RdpTwinDisplays {
    pub(crate) fn open(authority: &Authority, connection: u64) -> Result<Self> {
        let grant = authority
            .remote_display_grant()?
            .context("exclusive remote display required")?;
        let display_pipe = match &grant.backend {
            RemoteDisplayBackend::LoopbackRdp { display_pipe } => display_pipe.clone(),
            RemoteDisplayBackend::Idd => bail!("display grant is not backed by loopback RDP"),
        };

        let mut tracker = DisplayTracker::new()?;
        let observed = tracker.refresh()?;
        let mut original = Vec::with_capacity(observed.len());
        for mon in &observed {
            if let Ok(snap) = mon.snapshot() {
                original.push(snapshot_to_spec(&snap));
            }
        }
        let original = if original.is_empty() {
            vec![DisplayMonitorSpec {
                left: 0,
                top: 0,
                width: 1920,
                height: 1080,
                scale_percent: 100,
                primary: true,
            }]
        } else {
            DisplayMonitorSpec::normalize_layout(&original)?
        };

        Ok(Self {
            connection,
            grant,
            display_pipe,
            tracker,
            last: original,
            last_submitted_at: None,
            resubmitted: false,
            confirmed: None,
            work: Vec::new(),
        })
    }

    /// Synchronize the loopback RDP virtual monitors (`MS-RDPEDISP`) and
    /// physical work areas (`SPI_SETWORKAREA`) to match `monitors`.
    pub(crate) fn apply(
        &mut self,
        authority: &Authority,
        monitors: &[WorkspaceMonitor],
    ) -> Result<bool> {
        authority.verify_display_grant(&self.grant, false)?;
        let wanted = workspace_to_specs(monitors)?;

        let tracker_changed = self.tracker.take_changed();
        if !tracker_changed && self.confirmed.as_deref() == Some(monitors) {
            return Ok(false);
        }

        let _pixels = crate::native::PhysicalPixels::new()?;
        let mut mutated = false;

        if self.last != wanted {
            self.restore_work(authority, false)?;
            authority.verify_display_grant(&self.grant, false)?;
            submit_display_layout(&self.display_pipe, &wanted, false)?;
            self.last = wanted.clone();
            self.last_submitted_at = Some(Instant::now());
            self.resubmitted = false;
            self.confirmed = None;
            mutated = true;
        } else if !self.resubmitted
            && self.confirmed.as_deref() != Some(monitors)
            && self
                .last_submitted_at
                .is_some_and(|at| at.elapsed() >= LAYOUT_RESUBMIT_AFTER)
        {
            // TermService can drop an initial MS-RDPEDISP PDU if it arrives
            // right during session logon/reactivation stabilization. Re-issue
            // once after a bounded delay rather than starving until timeout.
            authority.verify_display_grant(&self.grant, false)?;
            submit_display_layout(&self.display_pipe, &wanted, false)?;
            self.last_submitted_at = Some(Instant::now());
            self.resubmitted = true;
            mutated = true;
        }

        let matched = self.verify(authority, &wanted, false)?;
        for (snapshot, monitor) in matched.iter().zip(monitors) {
            let (bounds, current) = match monitor_work(snapshot) {
                Ok(work) => work,
                Err(_) => {
                    authority.verify_display_grant(&self.grant, false)?;
                    bail!(anyremote_windows_control::Error::StateChanged);
                }
            };
            let [left, top, right, bottom] = monitor.work;
            let desired = Rect {
                left,
                top,
                right,
                bottom,
            };

            if let Some(pos) = self
                .work
                .iter()
                .position(|w| w.device_name == snapshot.device_name)
                && !self.work[pos].owns(&snapshot.device_name, (bounds, current))
            {
                self.work.remove(pos);
            }

            if current != desired {
                let original = self
                    .work
                    .iter()
                    .find(|w| w.device_name == snapshot.device_name)
                    .map_or(current, |w| w.original);
                set_work(desired)?;
                self.work.retain(|w| w.device_name != snapshot.device_name);
                self.work.push(SavedWorkArea {
                    device_name: snapshot.device_name.clone(),
                    bounds,
                    original,
                    applied: desired,
                });
                if monitor_work(snapshot).ok().map(|w| w.1) != Some(desired) {
                    authority.verify_display_grant(&self.grant, false)?;
                    bail!(anyremote_windows_control::Error::StateChanged);
                }
                mutated = true;
            }
        }

        let _ = self.tracker.take_changed();
        let newly_confirmed = self.confirmed.as_deref() != Some(monitors);
        self.confirmed = Some(monitors.to_vec());
        self.last_submitted_at = None;
        self.resubmitted = false;
        Ok(mutated || tracker_changed || newly_confirmed)
    }

    fn verify(
        &mut self,
        authority: &Authority,
        expected: &[DisplayMonitorSpec],
        cleanup: bool,
    ) -> Result<Vec<DisplaySnapshot>> {
        authority.verify_display_grant(&self.grant, cleanup)?;
        let observed = self.tracker.refresh()?;
        if observed.len() != expected.len() {
            bail!(anyremote_windows_control::Error::StateChanged);
        }

        let mut snapshots = Vec::with_capacity(observed.len());
        for mon in &observed {
            snapshots.push(mon.snapshot()?);
        }

        // Match each expected spec to a unique observed snapshot (independent of GDI order).
        let mut matched = Vec::with_capacity(expected.len());
        let mut used = vec![false; snapshots.len()];
        for spec in expected {
            let expected_dpi = (spec.scale_percent * 96 + 50) / 100;
            let found = snapshots.iter().enumerate().find(|(idx, s)| {
                !used[*idx]
                    && s.primary == spec.primary
                    && s.bounds.left == spec.left
                    && s.bounds.top == spec.top
                    && s.bounds.width() == spec.width
                    && s.bounds.height() == spec.height
                    && s.dpi == [expected_dpi, expected_dpi]
            });
            let Some((idx, snap)) = found else {
                bail!(anyremote_windows_control::Error::StateChanged);
            };
            used[idx] = true;
            matched.push(snap.clone());
        }

        authority.verify_display_grant(&self.grant, cleanup)?;
        Ok(matched)
    }

    fn restore_work(&mut self, authority: &Authority, cleanup: bool) -> Result<()> {
        if self.work.is_empty() {
            return Ok(());
        }
        authority.verify_display_grant(&self.grant, cleanup)?;
        let observed = self.tracker.refresh()?;
        let snapshots: Vec<DisplaySnapshot> =
            observed.iter().filter_map(|m| m.snapshot().ok()).collect();

        for saved in self.work.drain(..) {
            if let Some(snap) = snapshots
                .iter()
                .find(|s| s.device_name == saved.device_name)
                && let Ok(current) = monitor_work(snap)
                && saved.owns(&snap.device_name, current)
            {
                let _ = set_work(saved.original);
            }
        }
        Ok(())
    }

    pub(crate) fn restore(&mut self, authority: &Authority) -> Result<()> {
        let _pixels = crate::native::PhysicalPixels::new()?;
        authority.verify_display_grant(&self.grant, true)?;
        self.confirmed = None;
        self.restore_work(authority, true)?;
        // Keep the exclusive virtual monitor at its current client-adapted
        // resolution/DPI across brief disconnects/reconnects so reconnecting
        // clients do not bounce the entire desktop back and forth between
        // 192 DPI and 96 DPI. When the exclusive session itself exits, the
        // loopback RDP connection closes and Windows returns to physical displays.
        Ok(())
    }
}
