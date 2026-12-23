//! One IDD configuration shared by all APP views of an exclusive connection.
use super::*;
use anyremote_session::WorkspaceMonitor;
use anyremote_windows_control::Rect;
use windows::Win32::{
    Foundation::RECT,
    UI::WindowsAndMessaging::{SPI_SETWORKAREA, SystemParametersInfoW},
};

const GET_V1: u32 = (0x22 << 16) | (2 << 14) | (0x812 << 2);
const SET_V1: u32 = (0x22 << 16) | (2 << 14) | (0x813 << 2);
const GET_V2: u32 = (0x22 << 16) | (2 << 14) | (0x814 << 2);
const SET_V2: u32 = (0x22 << 16) | (2 << 14) | (0x815 << 2);

type Paths = [u32; 2 + MAX_PATHS * 5];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DriverAbi {
    V1,
    V2,
}

impl DriverAbi {
    fn max_monitors(self) -> usize {
        match self {
            Self::V1 => LEGACY_MAX_PATHS,
            Self::V2 => MAX_PATHS,
        }
    }
}

pub(crate) fn twin_scale_percent(dpi: u32) -> u32 {
    let clamped = dpi.clamp(96, 480);
    *STANDARD_PERCENT
        .iter()
        .min_by_key(|&&percent| {
            let effective = (percent * 96 + 50) / 100;
            (effective.abs_diff(clamped), std::cmp::Reverse(percent))
        })
        .expect("non-empty STANDARD_PERCENT")
}

pub(crate) fn twin_effective_dpi(dpi: u32) -> u32 {
    (twin_scale_percent(dpi) * 96 + 50) / 100
}

fn request(monitors: &[WorkspaceMonitor]) -> Paths {
    let mut paths = [0u32; 2 + MAX_PATHS * 5];
    paths[0] = 1;
    paths[1] = monitors.len() as u32;

    for (dst, m) in paths[2..].as_chunks_mut::<5>().0.iter_mut().zip(monitors) {
        let [l, t, r, b] = m.bounds;
        dst.copy_from_slice(&[
            l as u32,
            t as u32,
            (r - l) as u32,
            (b - t) as u32,
            twin_scale_percent(m.dpi),
        ]);
    }

    paths
}

fn read_with_abi(adapter: &Adapter, abi: DriverAbi) -> Result<Paths> {
    match abi {
        DriverAbi::V2 => {
            let mut current = [0u32; 2 + MAX_PATHS * 5];
            let mut len = 0;
            // SAFETY: this session-bound device fills one fixed-size, initialized output buffer.
            unsafe {
                DeviceIoControl(
                    adapter.device.0,
                    GET_V2,
                    None,
                    0,
                    Some(current.as_mut_ptr().cast()),
                    size_of_val(&current) as u32,
                    Some(&mut len),
                    None,
                )?;
            }
            ensure!(
                len as usize == size_of_val(&current)
                    && current[0] == 1
                    && (1..=MAX_PATHS as u32).contains(&current[1]),
                "invalid remote IDD v2 layout"
            );
            Ok(current)
        }
        DriverAbi::V1 => {
            let mut legacy = [0u32; 2 + LEGACY_MAX_PATHS * 5];
            let mut len = 0;
            // SAFETY: this session-bound device fills one fixed-size, initialized output buffer.
            unsafe {
                DeviceIoControl(
                    adapter.device.0,
                    GET_V1,
                    None,
                    0,
                    Some(legacy.as_mut_ptr().cast()),
                    size_of_val(&legacy) as u32,
                    Some(&mut len),
                    None,
                )?;
            }
            ensure!(
                len as usize == size_of_val(&legacy)
                    && legacy[0] == 1
                    && (1..=LEGACY_MAX_PATHS as u32).contains(&legacy[1]),
                "invalid remote IDD layout"
            );
            let mut current = [0u32; 2 + MAX_PATHS * 5];
            current[..legacy.len()].copy_from_slice(&legacy);
            Ok(current)
        }
    }
}

fn probe_abi(adapter: &Adapter) -> Result<(DriverAbi, Paths)> {
    if let Ok(paths) = read_with_abi(adapter, DriverAbi::V2) {
        return Ok((DriverAbi::V2, paths));
    }

    let paths = read_with_abi(adapter, DriverAbi::V1)?;
    Ok((DriverAbi::V1, paths))
}

fn submit_with_abi(
    adapter: &Adapter,
    authority: &Authority,
    abi: DriverAbi,
    wanted: &Paths,
    cleanup: bool,
) -> Result<()> {
    match abi {
        DriverAbi::V2 => adapter.submit(authority, SET_V2, wanted, cleanup),
        DriverAbi::V1 => {
            ensure!(
                wanted[1] as usize <= LEGACY_MAX_PATHS,
                "installed remote display driver supports at most 4 monitors; update driver for up to 8"
            );
            let legacy = &wanted[..2 + LEGACY_MAX_PATHS * 5];
            adapter.submit(authority, SET_V1, legacy, cleanup)
        }
    }
}

pub(crate) struct TwinDisplays {
    pub(crate) connection: u64,
    abi: DriverAbi,
    adapter: Adapter,
    original: Paths,
    last: Paths,
    confirmed: Option<Vec<WorkspaceMonitor>>,
    work: [Option<SavedWorkArea>; MAX_PATHS],
}

struct SavedWorkArea {
    identity: MonitorIdentity,
    bounds: Rect,
    original: Rect,
    applied: Rect,
}

impl SavedWorkArea {
    fn owns(&self, identity: &MonitorIdentity, (bounds, work): (Rect, Rect)) -> bool {
        self.identity == *identity && self.bounds == bounds && self.applied == work
    }
}

fn monitor_work(path: &Path) -> Result<(Rect, Rect)> {
    let area = crate::native::WorkArea::for_display(&path.snapshot)?;
    Ok((area.bounds, area.work))
}

fn set_work(area: Rect) -> Result<()> {
    let mut rect = RECT {
        left: area.left,
        top: area.top,
        right: area.right,
        bottom: area.bottom,
    };
    // SAFETY: SPI selects the verified monitor containing this physical RECT.
    // The pointer stays valid for the call and no persistent setting is written.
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

impl TwinDisplays {
    pub(crate) fn open(authority: &Authority, connection: u64) -> Result<Self> {
        let grant = authority
            .remote_display_grant()?
            .context("exclusive remote display required")?;
        let adapter = Adapter::open(authority, grant)?;
        let (abi, original) = probe_abi(&adapter)?;
        Ok(Self {
            connection,
            abi,
            adapter,
            original,
            last: original,
            confirmed: None,
            work: std::array::from_fn(|_| None),
        })
    }

    /// Synchronize the remote twin outputs and work areas to `monitors`.
    /// Returns `Ok(true)` when native display or work-area configuration changed,
    /// and `Ok(false)` when the already-confirmed configuration remained valid.
    pub(crate) fn apply(
        &mut self,
        authority: &Authority,
        monitors: &[WorkspaceMonitor],
    ) -> Result<bool> {
        authority.verify_display_grant(&self.adapter.grant, false)?;
        ensure!(
            monitors.len() <= self.abi.max_monitors(),
            "client monitor count ({}) exceeds installed remote display capacity ({})",
            monitors.len(),
            self.abi.max_monitors()
        );

        let tracker_changed = self.adapter.tracker.take_changed();
        if !tracker_changed && self.confirmed.as_deref() == Some(monitors) {
            return Ok(false);
        }

        let _pixels = crate::native::PhysicalPixels::new()?;
        let wanted = request(monitors);
        ensure!(
            read_with_abi(&self.adapter, self.abi)? == self.last,
            "remote display configuration changed externally"
        );

        let mut mutated = false;
        if self.last != wanted {
            self.restore_work(authority, false)?;
            submit_with_abi(&self.adapter, authority, self.abi, &wanted, false)?;
            self.last = wanted;
            self.confirmed = None;
            mutated = true;
        }

        let observed = self.verify(authority, &wanted, false)?;
        for (path, monitor) in observed.0.iter().zip(monitors) {
            let (bounds, current) = match monitor_work(path) {
                Ok(work) => work,
                Err(_) => {
                    self.adapter.verify_device(authority, false)?;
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
            let slot = &mut self.work[path.connector];
            if let Some(owned) = slot.as_ref()
                && !owned.owns(&path.identity, (bounds, current))
            {
                // Explorer/shell can update rcWork asynchronously after a DPI or
                // topology change (e.g. taskbar repositioning via ABM_SETPOS).
                // Drop the stale original baseline and reconcile to the client's
                // active workspace instead of permanently rejecting future updates.
                *slot = None;
            }
            if current != desired {
                let original = slot.as_ref().map_or(current, |s| s.original);
                set_work(desired)?;
                *slot = Some(SavedWorkArea {
                    identity: path.identity.clone(),
                    bounds,
                    original,
                    applied: desired,
                });
                ensure!(
                    monitor_work(path)?.1 == desired,
                    "assigned monitor did not apply the requested work area"
                );
                mutated = true;
            }
        }

        let _ = self.adapter.tracker.take_changed();
        let newly_confirmed = self.confirmed.as_deref() != Some(monitors);
        self.confirmed = Some(monitors.to_vec());
        Ok(mutated || tracker_changed || newly_confirmed)
    }

    fn verify(&mut self, authority: &Authority, expected: &Paths, cleanup: bool) -> Result<Layout> {
        self.adapter.verify_device(authority, cleanup)?;
        let observed = match self.adapter.layout(authority, cleanup) {
            Ok(layout) => layout,
            Err(error) => {
                if error.is::<EpochEnded>() {
                    return Err(error);
                }
                // Re-verify the display grant and adapter identity. If both are
                // intact, a monitor count/interface/connector mismatch right after
                // IddCxMonitorDeparture/Arrival is a transient PnP transition.
                self.adapter.verify_device(authority, cleanup)?;
                bail!(anyremote_windows_control::Error::StateChanged);
            }
        };
        let matches = observed.0.len() == expected[1] as usize
            && observed
                .0
                .iter()
                .zip(expected[2..].as_chunks::<5>().0)
                .all(|(path, p)| {
                    let s = &path.snapshot;
                    let b = s.bounds;
                    s.primary == (path.connector == 0)
                        && b.left == p[0] as i32
                        && b.top == p[1] as i32
                        && b.width() == p[2]
                        && b.height() == p[3]
                        && s.dpi == [(p[4] * 96 + 50) / 100; 2]
                });
        ensure!(matches, anyremote_windows_control::Error::StateChanged);
        Ok(observed)
    }

    fn restore_work(&mut self, authority: &Authority, cleanup: bool) -> Result<()> {
        if self.work.iter().all(Option::is_none) {
            return Ok(());
        }
        let observed = match self.adapter.layout(authority, cleanup) {
            Ok(layout) => layout,
            Err(error) if !cleanup && !error.is::<EpochEnded>() => {
                self.adapter.verify_device(authority, false)?;
                for slot in &mut self.work {
                    *slot = None;
                }
                return Ok(());
            }
            Err(error) => return Err(error),
        };
        for (connector, slot) in self.work.iter_mut().enumerate() {
            if let Some(owned) = slot.as_ref()
                && let Some(path) = observed.0.iter().find(|p| p.connector == connector)
                && let Ok(current) = monitor_work(path)
                && owned.owns(&path.identity, current)
            {
                let _ = set_work(owned.original);
                if cleanup {
                    ensure!(
                        monitor_work(path)?.1 == owned.original,
                        "assigned monitor work area restoration pending"
                    );
                }
            }
            *slot = None;
        }
        Ok(())
    }

    pub(crate) fn restore(&mut self, authority: &Authority) -> Result<()> {
        let _pixels = crate::native::PhysicalPixels::new()?;
        authority.verify_display_grant(&self.adapter.grant, true)?;
        self.confirmed = None;
        self.restore_work(authority, true)?;
        if read_with_abi(&self.adapter, self.abi)? != self.last {
            return Ok(());
        }
        if self.last != self.original {
            submit_with_abi(&self.adapter, authority, self.abi, &self.original, true)?;
            self.last = self.original;
        }
        let original = self.original;
        self.verify(authority, &original, true).map(drop)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restore_only_our_taskbar_reservation_on_the_same_offset_monitor() {
        let bounds = Rect {
            left: 3840,
            top: 450,
            right: 7680,
            bottom: 2610,
        };
        let with_taskbar = Rect {
            bottom: 2514,
            ..bounds
        };
        let identity = MonitorIdentity {
            interface: "second".into(),
            instance: "assigned".into(),
        };
        let saved = SavedWorkArea {
            identity: identity.clone(),
            bounds,
            original: with_taskbar,
            applied: bounds,
        };
        assert!(saved.owns(&identity, (bounds, bounds)));
        assert!(!saved.owns(&identity, (bounds, with_taskbar)));
        assert!(!saved.owns(&identity, (Rect { top: 0, ..bounds }, bounds)));
        assert!(!saved.owns(
            &MonitorIdentity {
                instance: "replaced".into(),
                ..identity
            },
            (bounds, bounds)
        ));
    }

    #[test]
    fn update_keeps_negative_origins_and_per_monitor_extents_in_driver_order() {
        let monitors = [
            WorkspaceMonitor {
                bounds: [0, 0, 3840, 2160],
                work: [0, 0, 3840, 2064],
                dpi: 192,
            },
            WorkspaceMonitor {
                bounds: [-1024, 450, 0, 1218],
                work: [-1024, 450, 0, 1170],
                dpi: 120,
            },
        ];
        let wire = request(&monitors);
        assert_eq!(&wire[..7], &[1, 2, 0, 0, 3840, 2160, 200]);
        assert_eq!(wire[7] as i32, -1024);
        assert_eq!(&wire[8..12], &[450, 1024, 768, 125]);
        assert_eq!(&wire[12..], &[0; 30]);
    }

    #[test]
    fn twin_scale_snaps_nonstandard_rdp_dpi_to_nearest_standard_idd_percent() {
        // All standard Windows DPIs map losslessly.
        for (dpi, pct) in [
            (96, 100),
            (120, 125),
            (144, 150),
            (168, 175),
            (192, 200),
            (216, 225),
            (240, 250),
            (288, 300),
        ] {
            assert_eq!(twin_scale_percent(dpi), pct);
            assert_eq!(twin_effective_dpi(dpi), dpi);
        }
        // Custom/fractional RDP DPIs snap to the nearest standard IDD percentage
        // (ties select the higher percentage), preventing verify() timeout loops.
        assert_eq!(twin_scale_percent(128), 125);
        assert_eq!(twin_effective_dpi(128), 120);
        assert_eq!(twin_scale_percent(132), 150);
        assert_eq!(twin_effective_dpi(132), 144);
        assert_eq!(twin_scale_percent(134), 150);
        assert_eq!(twin_effective_dpi(134), 144);
    }
}
