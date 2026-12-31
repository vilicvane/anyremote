//! One correction for non-client geometry that changes during our DPI resize.
//! This is not a convergence loop: a constrained outer rectangle, unknown
//! readback, external placement change or cancellation never grants another write.

use super::{PlacementGeometry, ResizeDpiTransition, ResizeReceipt, native};
use anyhow::Result;
use anyremote_windows_control::{Rect, TrackedWindow, WindowSnapshot};
use windows::Win32::{
    Graphics::Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFOEXW, MonitorFromWindow},
    UI::WindowsAndMessaging::{GWL_EXSTYLE, GWL_STYLE, GetMenu, GetWindowLongPtrW},
};

#[derive(Clone, Debug, PartialEq, Eq)]
struct Sample {
    geometry: PlacementGeometry,
    device: [u16; 32],
    monitor_dpi: u32,
    style: isize,
    extended_style: isize,
    menu: usize,
    owner: Option<usize>,
    visible: bool,
    enabled: bool,
    minimized: bool,
    maximized: bool,
    position: u64,
    layout: u64,
    input: u64,
}

impl Sample {
    fn read(target: &TrackedWindow, snapshot: &WindowSnapshot) -> Result<Self> {
        let mut monitor = MONITORINFOEXW::default();
        monitor.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
        // SAFETY: all queries read the retained HWND; monitor output is correctly
        // sized stack storage. No application message or cross-process pointer.
        let (style, extended_style, menu) = unsafe {
            GetMonitorInfoW(
                MonitorFromWindow(target.hwnd(), MONITOR_DEFAULTTONEAREST),
                &mut monitor.monitorInfo,
            )
            .ok()?;
            (
                GetWindowLongPtrW(target.hwnd(), GWL_STYLE),
                GetWindowLongPtrW(target.hwnd(), GWL_EXSTYLE),
                GetMenu(target.hwnd()).0 as usize,
            )
        };
        let monitor_dpi = native::monitor_dpi(target)?;
        target.validate()?;
        Ok(Self {
            geometry: PlacementGeometry {
                window: snapshot.window,
                client: crate::window_frame::root_content_rect(snapshot),
                dpi: snapshot.dpi,
            },
            device: monitor.szDevice,
            monitor_dpi,
            style,
            extended_style,
            menu,
            owner: snapshot.owner.map(|owner| owner.0 as usize),
            visible: snapshot.visible,
            enabled: snapshot.enabled,
            minimized: snapshot.minimized,
            maximized: snapshot.maximized,
            position: snapshot.position_revision,
            layout: snapshot.layout_revision,
            input: snapshot.input_revision,
        })
    }

    #[cfg(test)]
    fn capture(target: &TrackedWindow) -> Result<Self> {
        Self::read(target, &target.snapshot()?)
    }
}

fn insets(geometry: PlacementGeometry) -> Option<[i32; 4]> {
    let outer = geometry.window;
    let client = geometry.client;
    let result = [
        client.left.checked_sub(outer.left)?,
        client.top.checked_sub(outer.top)?,
        outer.right.checked_sub(client.right)?,
        outer.bottom.checked_sub(client.bottom)?,
    ];
    result.iter().all(|n| *n >= 0).then_some(result)
}

fn extent(rect: Rect) -> [u32; 2] {
    [rect.width(), rect.height()]
}

fn candidate(
    scale: ResizeDpiTransition,
    before: &Sample,
    after: &Sample,
    requested: [u32; 2],
    submitted: Rect,
) -> Option<()> {
    let old_insets = insets(scale.before)?;
    let new_insets = insets(after.geometry)?;
    let anchor = |g: PlacementGeometry| [g.window.left, g.window.top];
    let origin_changed = (before.geometry.client.left, before.geometry.client.top)
        != (after.geometry.client.left, after.geometry.client.top);
    if scale.before.dpi == scale.dpi
        || before.geometry.dpi != scale.dpi || after.geometry.dpi != scale.dpi
        || before.monitor_dpi != scale.dpi || after.monitor_dpi != scale.dpi
        || before.device != scale.device || after.device != scale.device
        || anchor(scale.before) != anchor(before.geometry)
        || anchor(after.geometry) != [submitted.left, submitted.top]
        || before.minimized || after.minimized || before.maximized || after.maximized
        || before.visible != after.visible || before.enabled != after.enabled
        || before.style != after.style || before.extended_style != after.extended_style
        || before.menu != after.menu || before.owner != after.owner
        || before.position.checked_add(u64::from(origin_changed)) != Some(after.position)
        || insets(before.geometry)? != old_insets || old_insets == new_insets
        // This is the critical clamp distinction: Windows/APP must have adopted
        // exactly the outer rectangle we submitted, not merely returned success.
        || after.geometry.window != submitted
        || extent(after.geometry.client) == requested
    {
        return None;
    }
    // The first submitted rectangle proves that new insets explain the entire
    // discrepancy. The one real second plan computes dimensions and fit using
    // those freshly observed insets and the original client request.
    Some(())
}

pub(super) fn resize(
    target: &TrackedWindow,
    plan: native::ResizePlan,
    scale: Option<ResizeDpiTransition>,
    deadline: std::time::Instant,
    claim_correction: impl FnOnce() -> bool,
) -> (Result<()>, Option<ResizeReceipt>) {
    let snapshot = match target.snapshot() {
        Ok(snapshot) => snapshot,
        Err(error) => return (Err(native::ResizeNotApplied(error.into()).into()), None),
    };
    let before = scale.and_then(|scale| {
        Sample::read(target, &snapshot)
            .ok()
            .map(|sample| (scale, sample))
    });
    if std::time::Instant::now() >= deadline {
        return (
            Err(native::ResizeNotApplied(anyhow::anyhow!(
                "viewport resize deadline elapsed before native entry"
            ))
            .into()),
            None,
        );
    }
    if let Err(error) = native::apply_resize_plan(target, &plan) {
        return (Err(error), None);
    }
    let measured = super::postwrite_snapshot(target).ok();
    let first = ResizeReceipt {
        submitted: plan.outer,
        client: plan.client,
        measured: measured.as_ref().map(|snapshot| PlacementGeometry {
            window: snapshot.window,
            client: snapshot.client,
            dpi: snapshot.dpi,
        }),
    };
    let Some(snapshot) = measured else {
        return (Ok(()), Some(first));
    };
    let Some((scale, before)) = before else {
        return (Ok(()), Some(first));
    };
    let Ok(after) = Sample::read(target, &snapshot) else {
        return (Ok(()), Some(first));
    };
    match correct(target, scale, &before, &after, plan, claim_correction) {
        Ok(applied) => (Ok(()), Some(applied)),
        Err(error) => (
            Err(anyhow::anyhow!(
                "viewport correction failed after initial write: {error:#}"
            )),
            Some(first),
        ),
    }
}

/// Consume the first write's observations. Separating this step lets native
/// tests establish both stable and invalidated receipts without changing the
/// production path's immediate, non-waiting readback or replaying its write.
fn correct(
    target: &TrackedWindow,
    scale: ResizeDpiTransition,
    before: &Sample,
    after: &Sample,
    plan: native::ResizePlan,
    claim_correction: impl FnOnce() -> bool,
) -> Result<ResizeReceipt> {
    let first = ResizeReceipt {
        submitted: plan.outer,
        client: plan.client,
        measured: Some(after.geometry),
    };
    let Some(()) = candidate(scale, before, after, plan.client, plan.outer) else {
        return Ok(first);
    };
    // A fresh full sample fences external movement, style/menu changes, and
    // observed A→B→A changes. Failed/changed samples preserve the FIRST receipt;
    // they must not accidentally adopt an external layout as our completion.
    let Ok(snapshot) = target.snapshot() else {
        return Ok(first);
    };
    if Sample::read(target, &snapshot).ok().as_ref() != Some(after) {
        return Ok(first);
    }
    let corrected = native::ResizePlan::fit_to(&snapshot, plan.requested, plan.area, plan.fit)?;
    if corrected.is_noop() || !claim_correction() {
        return Ok(first);
    }
    // At most one additional synchronous native call. A cancellation after the
    // claim retains the worker until this call really returns. If the APP clamps
    // this call, its real final extent wins; there is no third attempt.
    if let Err(error) = native::apply_resize_plan(target, &corrected) {
        // Do not return a transient StateChanged that could replay the original
        // write after it has already succeeded.
        anyhow::bail!("viewport DPI correction failed after initial resize: {error:#}");
    }
    crate::diagnostic!(
        "{}",
        serde_json::json!({
            "event":"viewport_inset_correction", "window_id":target.id().value(),
            "requested_client":plan.requested,
            "first_outer":[plan.outer.left,plan.outer.top,plan.outer.right,plan.outer.bottom],
            "corrected_outer":[corrected.outer.left,corrected.outer.top,corrected.outer.right,corrected.outer.bottom],
            "dpi":scale.dpi,
        })
    );
    Ok(ResizeReceipt {
        submitted: corrected.outer,
        client: corrected.client,
        measured: super::measure(target).ok(),
    })
}

#[cfg(test)]
mod tests;
