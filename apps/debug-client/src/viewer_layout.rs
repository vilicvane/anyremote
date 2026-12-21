//! Measure only the actual root-client image of each retained local viewer.
//! Windows supplies physical screen coordinates and the live stacking order.
use super::*;
use anyremote_session::MappedWindowLayoutEntry;
use windows::Win32::Graphics::Dwm::DWMWA_CLOAKED;

thread_local! { static REVISION: Cell<u64> = const { Cell::new(1) }; }

pub(super) fn changed() {
    REVISION.set(REVISION.get().wrapping_add(1));
}

pub(crate) fn revision() -> u64 {
    REVISION.get()
}

impl Viewer {
    pub(crate) fn workspace(&self) -> Result<anyremote_session::ViewerWorkspace> {
        use anyremote_session::{ViewerWorkspace, WorkspaceMonitor};
        use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MONITORINFO};
        let mut paths = anyremote_windows_control::observe_displays()?;
        paths.sort_by(|a, b| (!a.primary, &a.device_name).cmp(&(!b.primary, &b.device_name)));
        ensure!(
            paths.first().is_some_and(|p| p.primary),
            "missing primary display"
        );
        let mut monitors = Vec::with_capacity(paths.len());
        for p in paths {
            let mut info = MONITORINFO {
                cbSize: size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            // SAFETY: re-read the work area on the PMv2 viewer thread and reject a changed handle.
            unsafe { GetMonitorInfoW(p.monitor, &mut info).ok()? };
            let r = info.rcMonitor;
            let work = info.rcWork;
            let bounds = [r.left, r.top, r.right, r.bottom];
            ensure!(
                bounds == [p.bounds.left, p.bounds.top, p.bounds.right, p.bounds.bottom],
                "monitor changed during measurement"
            );
            monitors.push(WorkspaceMonitor {
                bounds,
                work: [work.left, work.top, work.right, work.bottom],
                dpi: p.dpi[0],
            });
        }
        let mut pt = POINT::default();
        // SAFETY: self owns the surface until this synchronous measurement returns.
        unsafe { ClientToScreen(self.surface, &mut pt).ok()? };
        let workspace = ViewerWorkspace {
            monitors,
            anchor_origin: [pt.x, pt.y],
        };
        workspace.validate()?;
        Ok(workspace)
    }
    pub(crate) fn presented_anchor(
        &self,
        attachment: u64,
    ) -> Option<crate::related_windows::Anchor> {
        if self.hidden_from_layout() {
            return None;
        }
        let entry = self.layout_entry(attachment)?;
        let picture = self.state.presented.borrow();
        let (_, geometry, _) = picture.as_ref()?.scene.window()?;
        Some(crate::related_windows::Anchor {
            source: geometry.client,
            origin: entry.origin,
            size: entry.size,
        })
    }

    pub(crate) fn layout_busy(&self, unsent_selection_press: bool) -> bool {
        self.state.modal_depth.get() != 0
            || self.state.remote_resize.get().is_some()
            || (!unsent_selection_press && self.state.contact.get() != 0)
    }

    fn layout_entry(&self, attachment: u64) -> Option<MappedWindowLayoutEntry> {
        if self.state.surface_empty.get() {
            return None;
        }
        let mapping_id = {
            let picture = self.state.presented.borrow();
            let picture = picture.as_ref()?;
            let (_, geometry, _) = picture.scene.window()?;
            let [l, t, r, b] = geometry.client;
            let root_size = [
                u32::try_from(r.checked_sub(l)?).ok()?,
                u32::try_from(b.checked_sub(t)?).ok()?,
            ];
            if attachment != picture.attachment || picture.crop.size != root_size {
                return None;
            }
            picture.mapping
        };
        let size = client_extent(self.surface).ok()?;
        if !size.iter().all(|n| (1..=16384).contains(n)) {
            return None;
        }
        let mut origin = POINT::default();
        // SAFETY: this is the live primary child on its PMv2 viewer thread.
        unsafe { ClientToScreen(self.surface, &mut origin) }
            .as_bool()
            .then_some(())?;
        Some(MappedWindowLayoutEntry {
            attachment,
            mapping_id,
            origin: [origin.x, origin.y],
            size,
        })
    }

    fn hidden_from_layout(&self) -> bool {
        if self.state.drag_passthrough.get() {
            return true;
        }
        let mut cloaked = 0u32;
        // SAFETY: DWM writes exactly one DWORD for this attribute. User32 can
        // report a visible root even when the shell cloaks its virtual desktop.
        unsafe {
            IsIconic(self.hwnd).as_bool()
                || !IsWindowVisible(self.surface).as_bool()
                || (DwmGetWindowAttribute(
                    self.hwnd,
                    DWMWA_CLOAKED,
                    (&raw mut cloaked).cast(),
                    size_of::<u32>() as u32,
                )
                .is_ok()
                    && cloaked != 0)
        }
    }
}

#[cfg(test)]
pub(crate) fn measure<'a>(
    anchor: u64,
    viewers: impl Iterator<Item = (u64, &'a Viewer)>,
) -> Option<Vec<MappedWindowLayoutEntry>> {
    measure_with_origin(anchor, viewers).map(|(_, entries)| entries)
}

pub(crate) fn measure_with_origin<'a>(
    anchor: u64,
    viewers: impl Iterator<Item = (u64, &'a Viewer)>,
) -> Option<([i32; 2], Vec<MappedWindowLayoutEntry>)> {
    let mut pending = Vec::new();
    for (attachment, viewer) in viewers {
        if viewer.hidden_from_layout() {
            continue;
        }
        pending.push((viewer.hwnd, viewer.layout_entry(attachment)?));
    }
    let origin = pending
        .iter()
        .find(|(_, w)| w.attachment == anchor)?
        .1
        .origin;
    for (_, entry) in &mut pending {
        entry.origin = [
            entry.origin[0].checked_sub(origin[0])?,
            entry.origin[1].checked_sub(origin[1])?,
        ];
    }
    if pending.len() == 1 {
        return Some((origin, vec![pending[0].1]));
    }
    // Start at an owned root and walk toward the back, starting over at the
    // first sibling. That keeps us on the viewer's desktop, including in tests.
    // Foreign handles are only traversed; no identity or geometry is read.
    let mut ordered = Vec::with_capacity(pending.len());
    // SAFETY: GetWindow is a read-only User32 z-order query. Abort on churn
    // or exhaustion rather than using guessed stacking order.
    unsafe {
        let mut hwnd = GetWindow(pending[0].0, GW_HWNDFIRST).ok()?;
        for _ in 0..4096 {
            if let Some(i) = pending.iter().position(|(root, _)| *root == hwnd) {
                ordered.push(pending.swap_remove(i).1);
                if pending.is_empty() {
                    return Some((origin, ordered));
                }
            }
            hwnd = GetWindow(hwnd, GW_HWNDNEXT).ok()?;
        }
    }
    None
}
