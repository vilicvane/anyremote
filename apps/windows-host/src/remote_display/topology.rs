//! A lease is owned by a mapped root even while that root is in the background.
//! Only the last retiring owner may remove paths added by the session.
use super::*;
use windows::Win32::Graphics::Gdi::HMONITOR;

#[derive(Clone)]
pub(crate) struct Path {
    pub(super) connector: usize,
    pub(super) identity: MonitorIdentity,
    pub(crate) snapshot: DisplaySnapshot,
}
impl Path {
    pub(crate) fn same_connector(&self, other: &Self) -> bool {
        self.connector == other.connector
    }
    pub(super) fn scale(&self) -> Scale {
        Scale {
            dpi: self.snapshot.dpi[0],
            revision: self.snapshot.revision,
        }
    }
}

pub(super) struct Layout(pub(super) Vec<Path>);
impl Layout {
    fn window(&self, target: &TrackedWindow, session_id: u32) -> Result<&Path> {
        let monitor = window_monitor(target, session_id)?;
        self.0
            .iter()
            .find(|path| path.snapshot.monitor == monitor)
            .context("source root is outside the assigned IDD")
    }

    fn request(
        &self,
        count: usize,
        added_dpi: u32,
        restorations: &[Restoration; MAX_PATHS],
    ) -> Result<Option<[u32; LEGACY_MAX_PATHS + 2]>> {
        topology_request(
            count,
            added_dpi,
            self.0.iter().map(|path| path.scale().dpi),
            restorations,
        )
    }
}

fn topology_request(
    count: usize,
    added_dpi: u32,
    observed: impl Iterator<Item = u32>,
    restorations: &[Restoration; MAX_PATHS],
) -> Result<Option<[u32; LEGACY_MAX_PATHS + 2]>> {
    ensure!(
        (1..=LEGACY_MAX_PATHS).contains(&count),
        "invalid IDD path count"
    );
    // 0x810 replaces every driver hint, unlike 0x811. Native readback may still
    // contain the old DPI after another path's restoration was accepted. Only
    // the existing controller's frame/restore proof may retire that intent.
    if restorations.iter().any(Restoration::unconfirmed) {
        return Ok(None);
    }
    let mut request = [0; LEGACY_MAX_PATHS + 2];
    request[0] = 1;
    request[1] = count as u32;
    for (slot, dpi) in request[2..2 + count]
        .iter_mut()
        .zip(observed.chain(std::iter::repeat(added_dpi)))
    {
        *slot = reversible_percent(dpi).context("existing display scale is not reproducible")?;
    }
    Ok(Some(request))
}

fn window_monitor(window: &TrackedWindow, session: u32) -> Result<HMONITOR> {
    let before = window.snapshot()?;
    let mut actual = 0;
    // SAFETY: the source identity is pinned and validated around both reads.
    let monitor = unsafe {
        ProcessIdToSessionId(before.pid, &mut actual)?;
        MonitorFromWindow(window.hwnd(), MONITOR_DEFAULTTONULL)
    };
    ensure!(
        actual == session && !monitor.is_invalid(),
        "source monitor or session changed"
    );
    if before != window.snapshot()? {
        bail!(anyremote_windows_control::Error::StateChanged);
    }
    Ok(monitor)
}

#[derive(Default)]
pub(crate) struct DisplayPool(Weak<RefCell<Group>>);

fn shell_display_ui(
    pid: u32,
    shell_pid: u32,
    class: &str,
    cloaked: impl FnOnce() -> Option<u32>,
) -> bool {
    if pid == 0 || pid != shell_pid {
        return false;
    }
    match class {
        "Shell_SecondaryTrayWnd" | "Shell_TrayWnd" | "WorkerW" | "Progman" => true,
        // Explorer creates one of these WS_VISIBLE but DWM-cloaked helper
        // windows per output. It is not an APP occupying the added screen.
        // A failed query, an unknown flag, or an uncloaked window stays occupied.
        "EdgeUiInputTopWndClass" => {
            // The observed owner-cloaked helper has exactly this value. Do not
            // generalize to shell-cloaked, inherited, or combined states.
            cloaked() == Some(windows::Win32::Graphics::Dwm::DWM_CLOAKED_APP)
        }
        _ => false,
    }
}

/// Removing an output also moves every window the user or APP put there.
/// Keep the session topology when a newly occupied output has become part
/// of the user's layout. The coordinator still owns its lifetime.
fn extensions_in_use(paths: &[Path]) -> Result<bool> {
    use windows::{
        Win32::{
            Foundation::{HWND, LPARAM},
            Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute},
            UI::WindowsAndMessaging::*,
        },
        core::BOOL,
    };
    struct Scan<'a> {
        paths: &'a [Path],
        shell_pid: u32,
        occupied: bool,
    }
    unsafe extern "system" fn check(hwnd: HWND, param: LPARAM) -> BOOL {
        // SAFETY: synchronous EnumWindows callback over the caller's stack.
        let scan = unsafe { &mut *(param.0 as *mut Scan) };
        // SAFETY: read-only observations of a top-level window from Windows.
        unsafe {
            if !scan.occupied && IsWindowVisible(hwnd).as_bool() {
                let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONULL);
                if scan.paths.iter().any(|p| p.snapshot.monitor == monitor) {
                    let mut pid = 0;
                    GetWindowThreadProcessId(hwnd, Some(&mut pid));
                    let mut class = [0; 64];
                    let n = GetClassNameW(hwnd, &mut class) as usize;
                    // Only the actual shell's per-monitor desktop/taskbar UI is
                    // implicit in the topology. Explorer folder windows count.
                    let shell_ui = shell_display_ui(
                        pid,
                        scan.shell_pid,
                        String::from_utf16_lossy(&class[..n]).as_str(),
                        || {
                            let mut flags = 0u32;
                            DwmGetWindowAttribute(
                                hwnd,
                                DWMWA_CLOAKED,
                                (&raw mut flags).cast(),
                                size_of::<u32>() as u32,
                            )
                            .ok()
                            .map(|()| flags)
                        },
                    );
                    scan.occupied = !shell_ui;
                }
            }
        }
        BOOL(1)
    }
    let mut shell_pid = 0;
    // SAFETY: query the desktop shell PID, then enumerate without activation.
    unsafe { GetWindowThreadProcessId(GetShellWindow(), Some(&mut shell_pid)) };
    let mut scan = Scan {
        paths,
        shell_pid,
        occupied: false,
    };
    // SAFETY: the callback only borrows scan for this synchronous call.
    unsafe { EnumWindows(Some(check), LPARAM((&raw mut scan) as isize)) }?;
    Ok(scan.occupied)
}

struct Group {
    adapter: Adapter,
    original: Vec<MonitorIdentity>,
    known: Vec<MonitorIdentity>,
    desired_count: usize,
    leases: Reservations,
    transition: TopologyTransition,
}

#[derive(Default)]
struct Reservations {
    holders: [bool; MAX_PATHS],
    // Shared with each controller through its lease, including after logical
    // detach. Do not keep a second pending flag with an independent lifetime.
    restorations: [Restoration; MAX_PATHS],
}

impl Reservations {
    fn reserve(&mut self, connector: usize) -> Result<()> {
        ensure!(!self.holders[connector], "display path is already leased");
        self.restorations[connector] = Restoration::default();
        self.holders[connector] = true;
        Ok(())
    }

    fn release(&mut self, connector: usize) -> Result<()> {
        if self.restorations[connector].dirty || self.restorations[connector].unconfirmed() {
            return Err(RestorePending.into());
        }
        self.holders[connector] = false;
        Ok(())
    }
}

#[cfg(test)]
#[path = "topology_tests.rs"]
mod scale_tests;

/// Driver receipt and observed monitor count are independent. In particular
/// closing during growth must never issue a shrink against a stale baseline.
#[derive(Default, Copy, Clone, PartialEq, Eq, Debug)]
enum TopologyTransition {
    #[default]
    Idle,
    Growing,
    Shrinking,
}

#[derive(PartialEq, Eq, Debug)]
enum Release {
    Done,
    Observe,
    Shrink,
}

impl TopologyTransition {
    fn release(self, original: usize, desired: usize, observed: usize) -> Release {
        if original == desired {
            return Release::Done;
        }
        match self {
            Self::Growing if observed < desired => Release::Observe,
            Self::Shrinking if observed != original => Release::Observe,
            Self::Shrinking => Release::Done,
            _ => Release::Shrink,
        }
    }
}

fn free_connector(
    current: usize,
    active_count: usize,
    held: &[bool; MAX_PATHS],
) -> Result<Option<usize>> {
    ensure!(
        current < active_count && active_count <= MAX_PATHS,
        "invalid assigned display topology"
    );
    if !held[current] {
        return Ok(Some(current));
    }
    Ok(held.iter().position(|occupied| !occupied))
}

impl DisplayPool {
    pub(crate) fn in_use(&self) -> bool {
        self.0.strong_count() != 0
    }
    pub(crate) fn take_changed(&self) -> bool {
        self.0
            .upgrade()
            .is_some_and(|group| group.borrow().adapter.tracker.take_changed())
    }

    pub(crate) fn reserve(
        &mut self,
        authority: &Authority,
        target: &TrackedWindow,
    ) -> Result<Option<PathLease>> {
        let Some(grant) = authority.remote_display_grant()? else {
            return Ok(None);
        };
        if matches!(
            grant.backend,
            crate::windows_session::RemoteDisplayBackend::LoopbackRdp { .. }
        ) {
            return Ok(None);
        }
        let domain = if let Some(existing) = self.0.upgrade() {
            ensure!(
                existing.borrow().adapter.grant == grant,
                "previous display epoch has not retired"
            );
            existing
        } else {
            let mut adapter = Adapter::open(authority, grant)?;
            let initial = adapter.layout(authority, false)?;
            let original: Vec<_> = initial.0.iter().map(|path| path.identity.clone()).collect();
            let group = Rc::new(RefCell::new(Group {
                adapter,
                known: original.clone(),
                desired_count: original.len(),
                original,
                leases: Reservations::default(),
                transition: TopologyTransition::Idle,
            }));
            self.0 = Rc::downgrade(&group);
            group
        };
        let mut group = domain.borrow_mut();
        ensure!(
            group.transition != TopologyTransition::Shrinking,
            "previous topology is restoring"
        );
        let layout = group.layout(authority, false)?;
        if group.transition == TopologyTransition::Growing {
            bail!(anyremote_windows_control::Error::StateChanged);
        }
        let source = layout
            .window(target, group.adapter.grant.session.session_id)?
            .clone();
        let mut unavailable = group.leases.holders;
        if unavailable[source.connector] {
            // A previous session may have preserved an output occupied by an
            // unrelated window. A free lease slot is not proof of a free screen.
            for path in &layout.0 {
                if !unavailable[path.connector] {
                    unavailable[path.connector] = extensions_in_use(std::slice::from_ref(path))?;
                }
            }
        }
        let Some(connector) = free_connector(source.connector, layout.0.len(), &unavailable)?
        else {
            return Ok(None);
        };
        // Growing the IDD requires resubmitting all existing scales. A custom
        // scale without a lossless driver hint remains owned by its user.
        if connector >= layout.0.len()
            && layout
                .0
                .iter()
                .any(|p| reversible_percent(p.scale().dpi).is_none())
        {
            return Ok(None);
        }
        group.leases.reserve(connector)?;
        drop(group);
        Ok(Some(PathLease {
            domain,
            connector,
            source,
        }))
    }
}

impl Group {
    fn layout(&mut self, authority: &Authority, cleanup: bool) -> Result<Layout> {
        let layout = self.adapter.layout(authority, cleanup)?;
        ensure!(
            layout.0.len() >= self.original.len() && layout.0.len() <= self.desired_count,
            "assigned topology changed outside the session"
        );
        for (path, expected) in layout.0.iter().zip(&self.known) {
            same_monitor(expected, &path.identity)?;
        }
        self.known.extend(
            layout
                .0
                .iter()
                .skip(self.known.len())
                .map(|p| p.identity.clone()),
        );
        if self.transition == TopologyTransition::Growing && layout.0.len() == self.desired_count {
            self.transition = TopologyTransition::Idle;
        }
        Ok(layout)
    }
}

// Clone only shares the same reservation between its controller and source.
// The runtime explicitly releases it after scale and window placement cleanup.
#[derive(Clone)]
pub(crate) struct PathLease {
    domain: Rc<RefCell<Group>>,
    connector: usize,
    source: Path,
}
impl PathLease {
    pub(crate) fn source(&self) -> &Path {
        &self.source
    }

    pub(super) fn restoration(&self) -> RefMut<'_, Restoration> {
        RefMut::map(self.domain.borrow_mut(), |group| {
            &mut group.leases.restorations[self.connector]
        })
    }

    pub(crate) fn prepare(&self, authority: &Authority) -> Result<Option<Path>> {
        let mut group = self.domain.borrow_mut();
        let layout = group.layout(authority, false)?;
        if let Some(path) = layout.0.get(self.connector) {
            return Ok(Some(path.clone()));
        }
        if group.transition != TopologyTransition::Growing {
            ensure!(
                self.connector == layout.0.len(),
                "new connector is not contiguous"
            );
            let Some(request) = layout.request(
                self.connector + 1,
                self.source.scale().dpi,
                &group.leases.restorations,
            )?
            else {
                return Ok(None);
            };
            // Set intent before the call so even an uncertain failure is
            // countermanded by the final retiring owner.
            group.desired_count = self.connector + 1;
            group
                .adapter
                .submit(authority, SET_TOPOLOGY, &request, false)?;
            group.transition = TopologyTransition::Growing;
            authority.verify_display_grant(&group.adapter.grant, false)?;
        }
        Ok(None)
    }

    pub(crate) fn verify(&self, authority: &Authority, cleanup: bool) -> Result<()> {
        authority.verify_display_grant(&self.domain.borrow().adapter.grant, cleanup)
    }

    pub(super) fn path(
        &self,
        authority: &Authority,
        window: Option<&TrackedWindow>,
        cleanup: bool,
    ) -> Result<Path> {
        let mut group = self.domain.borrow_mut();
        ensure!(
            group.leases.holders[self.connector],
            "display path lease retired"
        );
        let layout = group.layout(authority, cleanup)?;
        let path = layout
            .0
            .get(self.connector)
            .context("leased display path is unavailable")?;
        if let Some(window) = window {
            let current = layout.window(window, group.adapter.grant.session.session_id)?;
            ensure!(
                path.same_connector(current),
                "source window left its assigned monitor"
            );
            authority.verify_display_grant(&group.adapter.grant, cleanup)?;
        }
        Ok(path.clone())
    }

    pub(crate) fn check_window(
        &self,
        authority: &Authority,
        window: &TrackedWindow,
        expected: &Path,
        cleanup: bool,
    ) -> Result<()> {
        let mut group = self.domain.borrow_mut();
        let layout = group.layout(authority, cleanup)?;
        let current = layout.window(window, group.adapter.grant.session.session_id)?;
        same_monitor(&expected.identity, &current.identity)?;
        ensure!(
            current.connector == expected.connector
                && current.snapshot.bounds == expected.snapshot.bounds,
            "source window left its assigned monitor"
        );
        Ok(())
    }

    pub(crate) fn check_source(&self, authority: &Authority) -> Result<()> {
        let layout = self.domain.borrow_mut().layout(authority, true)?;
        let current = layout
            .0
            .get(self.source.connector)
            .context("original display path disappeared")?;
        same_monitor(&self.source.identity, &current.identity)?;
        ensure!(
            self.source.snapshot.bounds == current.snapshot.bounds,
            "original display bounds changed while window was mapped"
        );
        Ok(())
    }

    pub(super) fn write_scale(
        &self,
        authority: &Authority,
        percent: u32,
        cleanup: bool,
    ) -> Result<()> {
        let group = self.domain.borrow();
        ensure!(
            group.leases.holders[self.connector],
            "display path lease retired"
        );
        group.adapter.submit(
            authority,
            SET_SCALE,
            &[1, self.connector as u32, percent],
            cleanup,
        )?;
        authority.verify_display_grant(&group.adapter.grant, cleanup)
    }

    pub(crate) fn release(&self, authority: &Authority) -> Result<()> {
        let mut group = self.domain.borrow_mut();
        let original_count = group.original.len();
        if group.leases.holders.iter().filter(|v| **v).count() == 1
            && group.desired_count > original_count
        {
            let layout = group.layout(authority, true)?;
            match group
                .transition
                .release(original_count, group.desired_count, layout.0.len())
            {
                Release::Done => {}
                Release::Observe => return Err(RestorePending.into()),
                Release::Shrink => {
                    if extensions_in_use(&layout.0[original_count..])? {
                        crate::diagnostic!(
                            "preserved occupied remote IDD topology after last APP detach"
                        );
                        return group.leases.release(self.connector);
                    }
                    let Some(request) =
                        layout.request(original_count, 96, &group.leases.restorations)?
                    else {
                        return Err(RestorePending.into());
                    };
                    group
                        .adapter
                        .submit(authority, SET_TOPOLOGY, &request, true)?;
                    group.transition = TopologyTransition::Shrinking;
                    authority.verify_display_grant(&group.adapter.grant, true)?;
                    return Err(RestorePending.into());
                }
            }
        }
        group.leases.release(self.connector)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connector_allocation_keeps_the_current_output_if_free_and_never_reuses_a_held_path() {
        let mut held = [false; MAX_PATHS];
        assert_eq!(free_connector(1, 2, &held).unwrap(), Some(1));
        held[1] = true;
        assert_eq!(free_connector(1, 2, &held).unwrap(), Some(0));
        held[0] = true;
        assert_eq!(free_connector(1, 2, &held).unwrap(), Some(2));
        assert_eq!(
            free_connector(0, MAX_PATHS, &[true; MAX_PATHS]).unwrap(),
            None
        );
        assert!(free_connector(2, 2, &held).is_err());
    }

    #[test]
    fn native_container_ids_identify_the_connector_independently_of_enumeration_order() {
        for (index, number) in [
            (3, 0x9567754a),
            (1, 0x95677548),
            (2, 0x95677549),
            (0, 0x95677547),
        ] {
            let id = GUID::from_u128((number << 96) | 0xd88a_4f3e_94e3_d19b_c465_84a5);
            assert_eq!(connector_for_container(id), Some(index));
        }
        assert_eq!(connector_for_container(GUID::zeroed()), None);
    }

    #[test]
    fn closing_during_growth_observes_native_admission_before_shrinking_once() {
        use TopologyTransition::*;
        assert_eq!(Idle.release(1, 1, 1), Release::Done);
        assert_eq!(Growing.release(1, 2, 1), Release::Observe);
        assert_eq!(Growing.release(1, 2, 2), Release::Shrink);
        // Rejected submissions stay idle and may be retried on a cleanup event.
        assert_eq!(Idle.release(1, 2, 1), Release::Shrink);
        assert_eq!(Idle.release(1, 2, 2), Release::Shrink);
        assert_eq!(Shrinking.release(1, 2, 2), Release::Observe);
        assert_eq!(Shrinking.release(1, 2, 1), Release::Done);
    }
}
