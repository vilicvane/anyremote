//! One correction for non-client geometry that changes during our DPI resize.
//! This is not a convergence loop: a constrained outer rectangle, unknown
//! readback, external placement change or cancellation never grants another write.

use super::{PlacementGeometry, ResizeDpiTransition, native};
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
                client: snapshot.client,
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
    submitted: [i32; 2],
) -> Option<[i32; 2]> {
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
        || anchor(before.geometry) != anchor(after.geometry)
        || before.minimized || after.minimized || before.maximized || after.maximized
        || before.visible != after.visible || before.enabled != after.enabled
        || before.style != after.style || before.extended_style != after.extended_style
        || before.menu != after.menu || before.owner != after.owner
        || before.position.checked_add(u64::from(origin_changed)) != Some(after.position)
        || insets(before.geometry)? != old_insets || old_insets == new_insets
        // This is the critical clamp distinction: Windows/APP must have adopted
        // exactly the outer rectangle we submitted, not merely returned success.
        || extent(after.geometry.window).map(i64::from) != submitted.map(i64::from)
        || extent(after.geometry.client) == requested
    {
        return None;
    }
    // The observed inset change exactly accounts for the discrepancy because
    // the first outer extent is known. Never predict standard Windows chrome.
    let width = i32::try_from(
        i64::from(requested[0]) + i64::from(new_insets[0]) + i64::from(new_insets[2]),
    )
    .ok()?;
    let height = i32::try_from(
        i64::from(requested[1]) + i64::from(new_insets[1]) + i64::from(new_insets[3]),
    )
    .ok()?;
    (width > 0 && height > 0).then_some([width, height])
}

pub(super) fn resize(
    target: &TrackedWindow,
    size: [u32; 2],
    scale: Option<ResizeDpiTransition>,
    claim_correction: impl FnOnce() -> bool,
) -> Result<Option<PlacementGeometry>> {
    let snapshot = target.snapshot()?;
    let submitted = native::client_outer_extent(&snapshot, size)?;
    let before = scale.and_then(|scale| {
        Sample::read(target, &snapshot)
            .ok()
            .map(|sample| (scale, sample))
    });
    native::set_outer_extent(target, submitted)?;
    let measured = super::postwrite_snapshot(target).ok();
    let Some(snapshot) = measured else {
        return Ok(None);
    };
    let first = PlacementGeometry {
        window: snapshot.window,
        client: snapshot.client,
        dpi: snapshot.dpi,
    };
    let Some((scale, before)) = before else {
        return Ok(Some(first));
    };
    let Ok(after) = Sample::read(target, &snapshot) else {
        return Ok(Some(first));
    };
    correct(
        target,
        scale,
        &before,
        &after,
        size,
        submitted,
        claim_correction,
    )
}

/// Consume the first write's observations. Separating this step lets native
/// tests establish both stable and invalidated receipts without changing the
/// production path's immediate, non-waiting readback or replaying its write.
fn correct(
    target: &TrackedWindow,
    scale: ResizeDpiTransition,
    before: &Sample,
    after: &Sample,
    size: [u32; 2],
    submitted: [i32; 2],
    claim_correction: impl FnOnce() -> bool,
) -> Result<Option<PlacementGeometry>> {
    let first = after.geometry;
    let Some(corrected) = candidate(scale, before, after, size, submitted) else {
        return Ok(Some(first));
    };
    // A fresh full sample fences external movement, style/menu changes, and
    // observed A→B→A changes. Failed/changed samples preserve the FIRST receipt;
    // they must not accidentally adopt an external layout as our completion.
    if Sample::capture(target).ok().as_ref() != Some(after) || !claim_correction() {
        return Ok(Some(first));
    }
    // At most one additional synchronous native call. A cancellation after the
    // claim retains the worker until this call really returns. If the APP clamps
    // this call, its real final extent wins; there is no third attempt.
    if let Err(error) = native::set_outer_extent(target, corrected) {
        // Do not return a transient StateChanged that could replay the original
        // write after it has already succeeded.
        anyhow::bail!("viewport DPI correction failed after initial resize: {error:#}");
    }
    crate::diagnostic!(
        "{}",
        serde_json::json!({
            "event":"viewport_inset_correction", "window_id":target.id().value(),
            "requested_client":size, "first_outer":submitted, "corrected_outer":corrected,
            "dpi":scale.dpi,
        })
    );
    Ok(super::measure(target).ok())
}

#[cfg(test)]
mod tests;
