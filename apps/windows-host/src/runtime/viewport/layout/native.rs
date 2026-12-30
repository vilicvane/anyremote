use super::*;
use anyremote_windows_control::Rect;
use windows::Win32::{
    Foundation::LPARAM,
    UI::{
        Accessibility::NotifyWinEvent,
        Input::KeyboardAndMouse::{
            GetAsyncKeyState, VK_LBUTTON, VK_MBUTTON, VK_RBUTTON, VK_XBUTTON1, VK_XBUTTON2,
        },
        WindowsAndMessaging::{CHILDID_SELF, EVENT_SYSTEM_MOVESIZEEND, OBJID_WINDOW},
    },
};
use windows::core::BOOL;

#[derive(Clone)]
pub(super) struct Member {
    pub entry: Entry,
    pub target: TrackedWindow,
    pub plan: crate::native::ResizePlan,
    pub destination: Option<(WorkArea, u32)>,
}

/// EnumWindows is synchronous and ordered front to back. Collect only members
/// of this transaction; even a foreground window outside the group is read-only.
fn order(members: &[Member]) -> Result<Vec<usize>> {
    struct Scan<'a> {
        members: &'a [Member],
        found: Vec<usize>,
    }
    unsafe extern "system" fn visit(hwnd: HWND, data: LPARAM) -> BOOL {
        // SAFETY: the scan is borrowed for this synchronous enumeration only.
        let scan = unsafe { &mut *(data.0 as *mut Scan<'_>) };
        if let Some(i) = scan.members.iter().position(|m| m.target.hwnd() == hwnd) {
            scan.found.push(i);
        }
        true.into()
    }
    let mut scan = Scan {
        members,
        found: Vec::with_capacity(members.len()),
    };
    // SAFETY: EnumWindows finishes every callback before returning. The scan
    // and its member slice are live for the whole call.
    unsafe { EnumWindows(Some(visit), LPARAM((&raw mut scan) as isize)) }?;
    ensure!(
        scan.found.len() == members.len(),
        "layout root left the desktop"
    );
    Ok(scan.found)
}

pub(super) fn pointer_idle() -> Result<()> {
    let mut gui = GUITHREADINFO {
        cbSize: size_of::<GUITHREADINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: reads the foreground queue and current physical mouse buttons.
    unsafe {
        GetGUIThreadInfo(0, &mut gui)?;
        ensure!(
            gui.hwndCapture.is_invalid()
                && gui.hwndMoveSize.is_invalid()
                && (gui.flags
                    & (GUI_INMENUMODE | GUI_INMOVESIZE | GUI_POPUPMENUMODE | GUI_SYSTEMMENUMODE))
                    .0
                    == 0
                && [VK_LBUTTON, VK_RBUTTON, VK_MBUTTON, VK_XBUTTON1, VK_XBUTTON2]
                    .iter()
                    .all(|vk| GetAsyncKeyState(i32::from(vk.0)) >= 0),
            "pointer operation is active"
        );
    }
    Ok(())
}

/// `entered` distinguishes preflight failure from a native return. No queued
/// HWND mutation remains after EndDeferWindowPos returns on this worker.
pub(super) fn apply(
    members: &[Member],
    check: impl Fn() -> Result<()>,
    entered: &mut bool,
) -> Result<()> {
    let _pixels = crate::native::PhysicalPixels::new()?;
    check()?;
    let previous = order(members)?;
    let reorder = !previous.iter().copied().eq(0..members.len());
    let mut writes = Vec::new();
    for (i, m) in members.iter().enumerate() {
        let s = m.target.snapshot()?;
        ensure!(
            m.plan.matches_before(&s),
            anyremote_windows_control::Error::StaleGeometry
        );
        ensure!(
            crate::native::WorkArea::for_window(&m.target)? == m.plan.area,
            "layout display changed"
        );
        if let Some((destination, _)) = m.destination {
            destination.validate()?;
        }
        // Crossing a topmost band could promote a normal window or displace
        // another program's utility window. Only manage ordinary top-level roots.
        // SAFETY: reads the value of the extended style from the tracked window.
        let ex = unsafe { GetWindowLongPtrW(s.hwnd, GWL_EXSTYLE) } as u32;
        ensure!(
            ex & WS_EX_TOPMOST.0 == 0,
            "topmost windows retain their native order"
        );
        let insert_after = if reorder && i > 0 {
            Some(members[i - 1].target.hwnd())
        } else {
            None
        };
        if s.window != m.plan.outer || insert_after.is_some() {
            writes.push((s.hwnd, insert_after, m.plan.outer, s.window == m.plan.outer));
        }
    }
    if writes.is_empty() {
        return Ok(());
    }
    check()?;
    let pure_zorder_reorder = reorder && writes.iter().all(|(_, _, _, same_pos)| *same_pos);
    // SAFETY: all handles belong to the pinned targets above. DeferWindowPos
    // invalidates the batch on failure; only EndDeferWindowPos can apply it.
    unsafe {
        let mut batch = BeginDeferWindowPos(i32::try_from(writes.len())?)?;
        for (hwnd, after, rect, same_position) in writes {
            let mut flags = SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER;
            if after.is_none() {
                flags |= SWP_NOZORDER;
            }
            if same_position {
                flags |= SWP_NOMOVE;
            }
            batch = DeferWindowPos(batch, hwnd, after, rect.left, rect.top, 0, 0, flags)?;
        }
        *entered = true;
        EndDeferWindowPos(batch)?;
        if pure_zorder_reorder && let Some(front) = members.first() {
            // Pure Z-order reordering only emits EVENT_OBJECT_REORDER; notify
            // native occlusion trackers (such as Chromium) so newly uncovered
            // front windows immediately leave occluded state.
            NotifyWinEvent(
                EVENT_SYSTEM_MOVESIZEEND,
                front.target.hwnd(),
                OBJID_WINDOW.0,
                CHILDID_SELF as i32,
            );
        }
    }
    Ok(())
}

pub(super) fn geometry_intact(members: &[Member], placement: Placement) -> Result<Vec<Rect>> {
    let mut rects = Vec::<Rect>::with_capacity(members.len());
    for m in members {
        let s = m.target.snapshot()?;
        ensure!(
            s.visible
                && s.enabled
                && !s.minimized
                && match placement {
                    Placement::Arrange => !s.maximized,
                    Placement::Observe => m.plan.matches_observed_geometry(&s),
                    Placement::Twin => true,
                }
                && s.owner.is_none()
                && s.window == m.plan.outer
                && [s.client.width(), s.client.height()] == m.plan.client
                && crate::native::WorkArea::for_window(&m.target)?
                    == m.destination.map_or(m.plan.area, |(area, _)| area),
            "native layout did not settle at the planned geometry"
        );
        rects.push(s.client);
    }
    Ok(rects)
}

pub(super) fn readback(
    members: &[Member],
    anchor: u64,
    placement: Placement,
) -> Result<Vec<Entry>> {
    let order = order(members)?;
    let rects = geometry_intact(members, placement)?;
    ensure!(
        placement == Placement::Observe || order.iter().copied().eq(0..members.len()),
        "native order changed before layout readback"
    );
    let base = rects[members
        .iter()
        .position(|m| m.entry.attachment == anchor)
        .context("missing layout anchor")?];
    order
        .into_iter()
        .map(|i| {
            let m = &members[i];
            let r = rects[i];
            Ok(Entry {
                origin: [
                    r.left.checked_sub(base.left).context("layout x overflow")?,
                    r.top.checked_sub(base.top).context("layout y overflow")?,
                ],
                size: [r.width(), r.height()],
                ..m.entry
            })
        })
        .collect()
}
