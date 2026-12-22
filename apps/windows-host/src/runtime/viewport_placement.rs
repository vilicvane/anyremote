//! Placement ownership across a viewport/display transaction.
//!
//! Freeze BEFORE restoring the display. Poll AFTER the original display state
//! is confirmed. No Drop implementation writes to a window. The authority
//! callback must validate the SAME admitted Windows logon, not a new grant.
//! An asynchronous SetWindowPos is issued at most once; polling never retries it.

use anyhow::{Context, Result, bail, ensure};
use anyremote_windows_control::{Error as ControlError, Rect, TrackedWindow, WindowSnapshot};
use std::time::{Duration, Instant};
use windows::Win32::{
    Graphics::Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFOEXW, MonitorFromWindow},
    UI::{HiDpi::*, WindowsAndMessaging::*},
};

/// Bounded observation budget for a single posted SWP_ASYNCWINDOWPOS restoration.
/// If the target app clamps, rounds, or declines the exact original rectangle,
/// cleanup resolves to PreservedExternal without retrying or wedging the lease.
const RESTORE_WAIT_TIMEOUT: Duration = Duration::from_secs(2);
/// Bounded observation budget for WM_DPICHANGED settling after an owned display
/// scale rollback.
const RESTORE_DISPLAY_TIMEOUT: Duration = Duration::from_secs(4);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PlacementGeometry {
    pub window: Rect,
    pub client: Rect,
    /// HWND DPI, which can remain 96 for an unaware application. Monitor DPI is
    /// observed separately and is never inferred from this field.
    pub dpi: u32,
}

/// Evidence from this viewport's own scale intent, not a generic resize retry.
#[derive(Clone, Copy, Debug)]
pub(super) struct ResizeDpiTransition {
    pub before: PlacementGeometry,
    pub device: [u16; 32],
    pub dpi: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PendingReason {
    Display,
    Authority,
    Observation,
    NativeWrite,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RestoreStatus {
    /// Frozen; the caller can now restore the display configuration.
    Ready,
    Pending(PendingReason),
    Restored,
    /// Originally maximized and still maximized. No placement write was issued;
    /// Windows retains its own maximized geometry for the restored display.
    PreservedMaximized,
    /// External movement/state change relinquished placement ownership.
    PreservedExternal,
    AuthorityLost,
    /// Only the tracker's StaleTarget proves normal window lifetime termination.
    Closed,
}

/// Preparing a resize does not itself write. A stable placement that no longer
/// belongs to this transaction can still be captured, but must not be resized
/// or later restored to this lease's old rectangle.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ResizePreparation {
    Prepared,
    PreservedExternal,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Display {
    device: [u16; 32],
    dpi: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Observation {
    geometry: PlacementGeometry,
    display: Display,
    bounds: Rect,
    work: Rect,
    visible: bool,
    enabled: bool,
    minimized: bool,
    maximized: bool,
    position_revision: u64,
    layout_revision: u64,
    input_revision: u64,
}

impl Observation {
    fn normal(self) -> bool {
        self.visible && !self.minimized
    }

    fn same_state(self, other: Self) -> bool {
        self.visible == other.visible
            && self.minimized == other.minimized
            && self.maximized == other.maximized
    }

    fn placement_matches(self, other: Self) -> bool {
        self.geometry == other.geometry
            && self.display == other.display
            && self.bounds == other.bounds
            && self.work == other.work
            && self.same_state(other)
    }

    fn ownership_matches(self, other: Self) -> bool {
        self.placement_matches(other)
            && self.position_revision == other.position_revision
            && self.layout_revision == other.layout_revision
    }

    fn same_anchor(self, other: Self) -> bool {
        self.geometry.window.left == other.geometry.window.left
            && self.geometry.window.top == other.geometry.window.top
    }

    fn position_matches_dpi_transition(self, before: Self) -> bool {
        // The tracker counts client-origin changes as position changes too.
        // A DPI transition may change the non-client inset once without moving
        // the outer anchor. More observed changes are not explained by these
        // two snapshots, including an observed move away and back.
        let inset_changed = (self.geometry.client.left, self.geometry.client.top)
            != (before.geometry.client.left, before.geometry.client.top);
        self.same_anchor(before)
            && before
                .position_revision
                .checked_add(u64::from(inset_changed))
                == Some(self.position_revision)
    }
}

#[derive(Clone, Copy, Debug)]
enum ResizeCompletion {
    Pending,
    Succeeded,
    Failed,
}

#[derive(Clone, Copy, Debug)]
struct PendingResize {
    before: Observation,
    size: [u32; 2],
    completion: ResizeCompletion,
    measured: Option<PlacementGeometry>,
    submitted: Option<Rect>,
    work_area: Option<[Rect; 2]>,
    destination: Option<Display>,
}

impl PendingResize {
    fn state_matches(self, current: Observation) -> bool {
        let anchor = self.submitted.unwrap_or(self.before.geometry.window);
        current.normal()
            && [current.geometry.window.left, current.geometry.window.top]
                == [anchor.left, anchor.top]
            && current.same_state(self.before)
            && current.display == self.destination.unwrap_or(self.before.display)
            && (current.geometry.dpi == self.before.geometry.dpi
                || self
                    .destination
                    .is_some_and(|display| current.geometry.dpi == display.dpi))
            && self
                .work_area
                .is_none_or(|area| area == [current.bounds, current.work])
    }

    fn matches(self, current: Observation) -> bool {
        self.state_matches(current)
            && self.measured.map_or_else(
                || {
                    [
                        current.geometry.client.width(),
                        current.geometry.client.height(),
                    ] == self.size
                        && self
                            .submitted
                            .is_none_or(|outer| current.geometry.window == outer)
                },
                |measured| measured == current.geometry,
            )
    }
}

#[derive(Clone, Copy, Debug)]
struct PendingScale {
    before: Observation,
    dpi: u32,
}

impl PendingScale {
    fn matches(self, current: Observation) -> bool {
        current.normal()
            && current.same_anchor(self.before)
            && current.same_state(self.before)
            && current.display.device == self.before.display.device
            && current.display.dpi == self.dpi
    }

    fn can_recover_previous(
        self,
        current: Observation,
        original: Observation,
        translated: bool,
    ) -> bool {
        // An unconfirmed hint owns no new geometry. It may only defer the
        // decision until the original display returns, preserving the last
        // already-managed placement on that display as an exact readback gate.
        self.before.display == original.display
            && self.before.geometry.dpi == original.geometry.dpi
            && (self.before.same_anchor(original) || translated)
            && self.before.same_state(original)
            && current.normal()
            && !current.maximized
            && current.same_state(self.before)
            && current.position_matches_dpi_transition(self.before)
            && current.display.device == self.before.display.device
            && current.display.dpi != self.before.display.dpi
            && current.display.dpi != self.dpi
    }
}

#[derive(Clone, Copy, Debug)]
enum Phase {
    Managed,
    Frozen(Observation),
    /// The failed scale was never adopted. Only an exact return to this
    /// pre-hint managed placement permits restoring the earlier original.
    ScaleRollback {
        before: Observation,
        scaled: Observation,
    },
    Waiting,
    Finished(RestoreStatus),
}

#[derive(Debug)]
struct PlacementModel {
    original: Observation,
    managed: Observation,
    preserve_external: bool,
    /// Once this request has preserved an unowned placement, later samples in
    /// the same request cannot claim it again. Only begin_update starts anew.
    unwritten_external: bool,
    translated: bool,
    phase: Phase,
    resize: Option<PendingResize>,
    scale: Option<PendingScale>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Decision {
    Status(RestoreStatus),
    Write { rectangle: Rect, keep_anchor: bool },
}

impl PlacementModel {
    fn new(original: Observation) -> Result<Self> {
        ensure!(
            original.normal(),
            "viewport placement requires a visible non-minimized window"
        );
        Ok(Self::captured(original))
    }

    fn captured(original: Observation) -> Self {
        Self {
            original,
            managed: original,
            preserve_external: false,
            unwritten_external: false,
            translated: false,
            phase: Phase::Managed,
            resize: None,
            scale: None,
        }
    }

    fn begin_update(&mut self, current: Observation) -> Result<()> {
        ensure!(
            matches!(self.phase, Phase::Managed),
            "placement restoration already began"
        );
        ensure!(
            self.resize.is_none(),
            "native resize is still being observed"
        );
        if !current.ownership_matches(self.managed) {
            if current.display == self.original.display && !self.preserve_external {
                // A new viewport operation cannot undo an intervening user move.
                self.original = current;
                self.translated = false;
            } else {
                // The display is already adapted. There is no sound original-
                // display interpretation of an externally chosen new placement.
                self.preserve_external = true;
            }
            self.managed = current;
        }
        ensure!(
            current.normal(),
            "viewport window is no longer visible and non-minimized"
        );
        if self.unwritten_external {
            // This is a new explicit transaction. The old scale marker could
            // not attribute any geometry and cannot grant this request rights.
            // The independent display controller still owns actual hint/restore
            // confirmation; clearing this marker does not clear that obligation.
            self.scale = None;
        }
        self.unwritten_external = false;
        Ok(())
    }

    fn begin_scale(&mut self, current: Observation, dpi: u32) -> Result<ResizePreparation> {
        ensure!(
            matches!(self.phase, Phase::Managed),
            "placement restoration already began"
        );
        ensure!(
            self.resize.is_none() && self.scale.is_none(),
            "previous placement write is still being observed"
        );
        ensure!(
            dpi > 0 && current.normal(),
            "invalid source scale preparation"
        );
        let prepared = self.observe_unwritten(current, true)?;
        if prepared == ResizePreparation::PreservedExternal {
            return Ok(prepared);
        }
        self.scale = Some(PendingScale {
            before: current,
            dpi,
        });
        Ok(ResizePreparation::Prepared)
    }

    fn prepare_resize(
        &mut self,
        current: Observation,
        size: [u32; 2],
    ) -> Result<ResizePreparation> {
        ensure!(
            size.iter().all(|axis| (64..=8192).contains(axis)),
            "invalid physical client extent"
        );
        let prepared = self.observe_unwritten(current, true)?;
        if prepared == ResizePreparation::PreservedExternal {
            return Ok(prepared);
        }
        self.resize = Some(PendingResize {
            before: current,
            size,
            completion: ResizeCompletion::Pending,
            measured: None,
            submitted: None,
            work_area: None,
            destination: None,
        });
        Ok(ResizePreparation::Prepared)
    }

    fn observe_unwritten(
        &mut self,
        current: Observation,
        native_mode_owned: bool,
    ) -> Result<ResizePreparation> {
        ensure!(
            matches!(self.phase, Phase::Managed),
            "placement restoration already began"
        );
        ensure!(
            self.resize.is_none(),
            "previous native resize is still being observed"
        );
        ensure!(
            current.normal(),
            "viewport window is no longer visible and non-minimized"
        );
        if self.unwritten_external {
            return Ok(ResizePreparation::PreservedExternal);
        }
        // A scale can settle before the requested client resize. Adopt only the
        // exact target display/DPI and unchanged anchor/state, keeping original.
        if native_mode_owned && self.scale.is_some_and(|scale| scale.matches(current)) {
            self.managed = current;
            self.scale = None;
        }
        if !native_mode_owned || !current.ownership_matches(self.managed) {
            // A stable sample is not a transient read failure. Neither an APP's
            // response to DPI nor an external move can be attributed from these
            // snapshots alone. Preserve it without replacing the old baseline or
            // claiming that a resize happened. Display rollback remains owned by
            // the controller, including any still-unconfirmed scale intent.
            self.preserve_external = true;
            self.unwritten_external = true;
            let rect = |r: Rect| [r.left, r.top, r.right, r.bottom];
            let state = |o: Observation| [o.visible, o.minimized, o.maximized];
            crate::diagnostic!(
                "unwritten viewport placement preserved: outer {:?}->{:?}; client {:?}->{:?}; HWND/monitor DPI {:?}->{:?}; position/layout {:?}->{:?}; same_device={}; same_bounds/work={:?}; state {:?}->{:?}; scale_target={:?}; native_mode_owned={native_mode_owned}",
                rect(self.managed.geometry.window),
                rect(current.geometry.window),
                rect(self.managed.geometry.client),
                rect(current.geometry.client),
                [self.managed.geometry.dpi, self.managed.display.dpi],
                [current.geometry.dpi, current.display.dpi],
                [self.managed.position_revision, self.managed.layout_revision],
                [current.position_revision, current.layout_revision],
                self.managed.display.device == current.display.device,
                [
                    self.managed.bounds == current.bounds,
                    self.managed.work == current.work
                ],
                state(self.managed),
                state(current),
                self.scale.map(|scale| scale.dpi)
            );
            return Ok(ResizePreparation::PreservedExternal);
        }
        Ok(ResizePreparation::Prepared)
    }

    fn record_unwritten(
        &mut self,
        current: Observation,
        native_mode_owned: bool,
    ) -> Result<ResizePreparation> {
        let prepared = self.observe_unwritten(current, native_mode_owned)?;
        if prepared == ResizePreparation::Prepared {
            self.record_applied(current)?;
        }
        Ok(prepared)
    }

    fn resize_completed(
        &mut self,
        completion: ResizeCompletion,
        measured: Option<PlacementGeometry>,
    ) {
        if let Some(resize) = &mut self.resize {
            resize.completion = completion;
            resize.measured = measured;
        }
    }

    fn record_applied(&mut self, current: Observation) -> Result<()> {
        ensure!(
            matches!(self.phase, Phase::Managed),
            "placement restoration already began"
        );
        ensure!(
            !self.unwritten_external,
            "unwritten external placement cannot be recorded as our write"
        );
        if let Some(resize) = self.resize {
            ensure!(
                matches!(resize.completion, ResizeCompletion::Succeeded),
                "native resize completion was not successful"
            );
            // An APP may clamp its size, but native completion never authorizes
            // adopting a concurrent move, display change or window state change.
            ensure!(
                resize.state_matches(current),
                "source placement changed during resize"
            );
            ensure!(
                if resize.submitted.is_some() && !current.same_anchor(resize.before) {
                    resize.matches(current)
                } else {
                    resize
                        .measured
                        .is_none_or(|measured| measured == current.geometry)
                },
                "source placement changed after measured resize"
            );
            self.translated |= resize.submitted.is_some() && !current.same_anchor(resize.before);
        }
        if let Some(scale) = self.scale {
            ensure!(
                scale.matches(current),
                "source placement changed during scale adaptation"
            );
        }
        // Store actual geometry, including APP minimum-size clamping, never the
        // requested geometry. Caller must first begin_update on every new request.
        self.managed = current;
        self.resize = None;
        self.scale = None;
        Ok(())
    }

    fn finish(&mut self, status: RestoreStatus) -> RestoreStatus {
        self.phase = Phase::Finished(status);
        status
    }

    fn authority(&mut self, result: Result<bool>) -> Option<RestoreStatus> {
        if let Phase::Finished(status) = self.phase {
            return Some(status);
        }
        match result {
            Ok(true) => None,
            Ok(false) => Some(self.finish(RestoreStatus::AuthorityLost)),
            Err(_) => Some(RestoreStatus::Pending(PendingReason::Authority)),
        }
    }

    fn freeze(&mut self, current: Observation) -> RestoreStatus {
        match self.phase {
            Phase::Finished(status) => status,
            Phase::Frozen(_) | Phase::ScaleRollback { .. } => RestoreStatus::Ready,
            Phase::Waiting => RestoreStatus::Pending(PendingReason::NativeWrite),
            Phase::Managed => {
                if let Some(resize) = self.resize {
                    match resize.completion {
                        ResizeCompletion::Pending => {
                            return RestoreStatus::Pending(PendingReason::NativeWrite);
                        }
                        ResizeCompletion::Succeeded if resize.matches(current) => {
                            // The write returned successfully but its first
                            // snapshot may have failed with StateChanged. A
                            // later exact native read retains the old baseline.
                            self.managed = current;
                            self.translated |=
                                resize.submitted.is_some() && !current.same_anchor(resize.before);
                        }
                        ResizeCompletion::Succeeded | ResizeCompletion::Failed => {
                            // A returned failure is no future write. Unchanged
                            // placement can use the prior managed state; unknown
                            // movement is preserved, never inferred as our write.
                            if !current.ownership_matches(resize.before) {
                                return self.finish(RestoreStatus::PreservedExternal);
                            }
                        }
                    }
                    self.resize = None;
                }
                if self.preserve_external {
                    return self.finish(RestoreStatus::PreservedExternal);
                }
                if let Some(scale) = self.scale.take() {
                    if scale.matches(current) {
                        // WM_DPICHANGED may have completed before record_applied.
                        // This only owns the same anchor on the exact target display
                        // at the requested DPI; it never adopts an external move.
                        self.managed = current;
                    } else if scale.before.ownership_matches(self.managed)
                        && scale.can_recover_previous(current, self.original, self.translated)
                    {
                        self.phase = Phase::ScaleRollback {
                            before: scale.before,
                            scaled: current,
                        };
                        return RestoreStatus::Ready;
                    }
                }
                // Geometric revisions reject an observed A->B->A change. Input
                // revisions also cover focus and delayed same-shape WinEvents;
                // those do not relinquish placement ownership.
                if !current.ownership_matches(self.managed) || !current.normal() {
                    return self.finish(RestoreStatus::PreservedExternal);
                }
                self.phase = Phase::Frozen(current);
                RestoreStatus::Ready
            }
        }
    }

    #[cfg(test)]
    fn decide(&mut self, current: Observation) -> Result<Decision> {
        self.decide_with_display_rollback(current, true)
    }

    fn decide_with_display_rollback(
        &mut self,
        current: Observation,
        expect_display_rollback: bool,
    ) -> Result<Decision> {
        if let Phase::Finished(status) = self.phase {
            return Ok(Decision::Status(status));
        }
        ensure!(
            !matches!(self.phase, Phase::Managed),
            "freeze placement before restoring the display"
        );
        if current.display.device != self.original.display.device {
            return Ok(Decision::Status(
                self.finish(RestoreStatus::PreservedExternal),
            ));
        }
        if let Phase::ScaleRollback { before, scaled } = self.phase
            && (!current.same_state(before) || !current.position_matches_dpi_transition(scaled))
        {
            return Ok(Decision::Status(
                self.finish(RestoreStatus::PreservedExternal),
            ));
        }
        if current.display.dpi != self.original.display.dpi
            || current.geometry.dpi != self.original.geometry.dpi
        {
            if !expect_display_rollback {
                // Without an owned per-window display rollback (e.g. session-wide
                // twin display switched DPI while this window was mapped), the
                // original DPI will never return on detach. Preserve cleanly
                // instead of blocking the session lease indefinitely.
                return Ok(Decision::Status(
                    self.finish(RestoreStatus::PreservedExternal),
                ));
            }
            return Ok(Decision::Status(RestoreStatus::Pending(
                PendingReason::Display,
            )));
        }
        if let Phase::ScaleRollback { before, .. } = self.phase {
            // Restoring the display is not permission to guess how the window
            // should look. Require both outer/client rectangles and HWND DPI to
            // equal the pre-hint managed snapshot; layout revisions can change
            // during the DPI round trip. Position changes were separately
            // limited to the one observed client-inset transition per leg.
            if !current.placement_matches(before) {
                return Ok(Decision::Status(
                    self.finish(RestoreStatus::PreservedExternal),
                ));
            }
            self.phase = Phase::Frozen(current);
        }
        if current.placement_matches(self.original) {
            return Ok(Decision::Status(self.finish(RestoreStatus::Restored)));
        }
        if self.original.maximized || current.maximized {
            let status = if self.original.maximized && current.same_state(self.original) {
                RestoreStatus::PreservedMaximized
            } else {
                RestoreStatus::PreservedExternal
            };
            return Ok(Decision::Status(self.finish(status)));
        }
        if matches!(self.phase, Phase::Waiting) {
            return Ok(Decision::Status(RestoreStatus::Pending(
                PendingReason::NativeWrite,
            )));
        }
        let Phase::Frozen(frozen) = self.phase else {
            unreachable!()
        };
        let same_anchor = current.geometry.window.left == frozen.geometry.window.left
            && current.geometry.window.top == frozen.geometry.window.top;
        let dpi_transition = frozen.display.device == current.display.device
            && frozen.display.dpi != current.display.dpi
            && current.geometry.dpi == self.original.geometry.dpi
            && same_anchor;
        // A genuine DPI transition may change size/insets non-proportionally
        // (WM_GETDPISCALEDSIZE); permit it only while preserving the outer anchor.
        // Snapshots cannot distinguish a concurrent same-anchor manual resize.
        let allowed = current.same_state(frozen)
            && current.normal()
            && (current.geometry == frozen.geometry || dpi_transition);
        if !allowed {
            return Ok(Decision::Status(
                self.finish(RestoreStatus::PreservedExternal),
            ));
        }
        let keep_anchor = dpi_transition && !self.translated;
        if keep_anchor
            && (current.geometry.window.left != self.original.geometry.window.left
                || current.geometry.window.top != self.original.geometry.window.top)
        {
            // Automatic DPI resizing is not authority to move a window back to
            // another anchor. Display restoration is still the caller's duty.
            return Ok(Decision::Status(
                self.finish(RestoreStatus::PreservedExternal),
            ));
        }
        Ok(Decision::Write {
            rectangle: self.original.geometry.window,
            keep_anchor,
        })
    }
}

pub(crate) struct PlacementLease {
    target: TrackedWindow,
    model: PlacementModel,
    restore_wait_deadline: Option<Instant>,
    display_wait_deadline: Option<Instant>,
    #[cfg(test)]
    last_restore_observation: Option<String>,
}

impl PlacementLease {
    pub(super) fn restore_deadline(&self) -> Option<Instant> {
        match (self.restore_wait_deadline, self.display_wait_deadline) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    pub(super) fn pending_native_update(&self) -> bool {
        self.model.resize.is_some() || self.model.scale.is_some()
    }
    /// Mode-only admission can begin while minimized. Its icon rectangle is
    /// never a viewport restore rectangle: the source retains WINDOWPLACEMENT,
    /// and establishes a normal geometry baseline only after its own mode write.
    pub(super) fn capture_mode(target: &TrackedWindow) -> Result<Self> {
        let original = observe(target)?;
        ensure!(
            original.visible || original.minimized,
            "mode source is hidden"
        );
        Ok(Self {
            target: target.clone(),
            model: PlacementModel::captured(original),
            restore_wait_deadline: None,
            display_wait_deadline: None,
            #[cfg(test)]
            last_restore_observation: None,
        })
    }

    pub(super) fn record_mode_applied(
        &mut self,
        measured: &super::window_mode::native::Observation,
    ) -> Result<()> {
        ensure!(
            matches!(self.model.phase, Phase::Managed)
                && self.model.resize.is_none()
                && self.model.scale.is_none(),
            "mode completion conflicts with viewport restoration"
        );
        let snapshot = self.target.snapshot()?;
        ensure!(
            measured.matches_snapshot(&snapshot),
            ControlError::StateChanged
        );
        let current = observe(&self.target)?;
        ensure!(
            measured.matches_snapshot(&self.target.snapshot()?),
            ControlError::StateChanged
        );
        // This baseline is geometry-only. The original minimized mode and its
        // saved normal bounds remain in Source::modes until final cleanup.
        if self.model.original.minimized && current.normal() {
            self.model.original = current;
        }
        self.model.managed = current;
        Ok(())
    }

    /// The mode owner will restore the complete native placement. This gate
    /// checks the same display rollback without issuing the ordinary rectangle
    /// write, which could overwrite the saved normal bounds of a maximized APP.
    pub(super) fn mode_restore_ready(
        &mut self,
        expect_display_rollback: bool,
    ) -> Result<RestoreStatus> {
        let current = match self.read()? {
            Ok(value) => value,
            Err(status) => return Ok(status),
        };
        if let Phase::Finished(status) = self.model.phase {
            self.display_wait_deadline = None;
            return Ok(status);
        }
        let Phase::Frozen(frozen) = self.model.phase else {
            return Ok(RestoreStatus::Pending(PendingReason::Observation));
        };
        if current.display.device != frozen.display.device || !current.same_state(frozen) {
            self.display_wait_deadline = None;
            return Ok(self.model.finish(RestoreStatus::PreservedExternal));
        }
        if current.display.dpi != self.model.original.display.dpi
            || current.geometry.dpi != self.model.original.geometry.dpi
        {
            if !expect_display_rollback {
                self.display_wait_deadline = None;
                return Ok(self.model.finish(RestoreStatus::PreservedExternal));
            }
            let now = Instant::now();
            let deadline = *self
                .display_wait_deadline
                .get_or_insert_with(|| now + RESTORE_DISPLAY_TIMEOUT);
            if now >= deadline {
                self.display_wait_deadline = None;
                crate::diagnostic!(
                    "mode placement display rollback timed out: original_dpi={:?}, current_dpi={:?}",
                    [
                        self.model.original.display.dpi,
                        self.model.original.geometry.dpi
                    ],
                    [current.display.dpi, current.geometry.dpi]
                );
                return Ok(self.model.finish(RestoreStatus::PreservedExternal));
            }
            return Ok(RestoreStatus::Pending(PendingReason::Display));
        }
        self.display_wait_deadline = None;
        if !mode_restore_ownership(current, frozen) {
            return Ok(self.model.finish(RestoreStatus::PreservedExternal));
        }
        Ok(RestoreStatus::Ready)
    }

    pub(crate) fn capture(target: &TrackedWindow) -> Result<Self> {
        Ok(Self {
            target: target.clone(),
            model: PlacementModel::new(observe(target)?)?,
            restore_wait_deadline: None,
            display_wait_deadline: None,
            #[cfg(test)]
            last_restore_observation: None,
        })
    }

    /// Rebaseline placement after a twin-display cross-monitor hop whose
    /// WM_DPICHANGED may have reshaped the window on the destination monitor.
    /// Relinquishes restoration of the old display's rectangle while adopting
    /// the settled destination geometry for subsequent resizes.
    pub(super) fn rebaseline_after_twin_hop(&mut self) -> Result<()> {
        let current = observe(&self.target)?;
        self.model.resize = None;
        self.model.scale = None;
        self.model.preserve_external = true;
        self.model.unwritten_external = false;
        self.model.managed = current;
        Ok(())
    }

    /// Call before EACH viewport operation, before modifying either display or
    /// window. An external change while the original display is still active
    /// becomes the new baseline; after adaptation it relinquishes restoration.
    pub(crate) fn begin_update(&mut self) -> Result<()> {
        self.model.begin_update(observe(&self.target)?)
    }

    /// Before submitting a scale hint, retain its original anchor and exact
    /// display identity. An uncertain setter failure must keep this marker and
    /// the caller's display-restoration obligation. This is not a DPI success.
    pub(super) fn begin_scale(&mut self, expected_dpi: u32) -> Result<ResizePreparation> {
        self.model.begin_scale(observe(&self.target)?, expected_dpi)
    }

    /// Only for proof that the scale hint was never submitted.
    pub(crate) fn cancel_scale(&mut self) {
        self.model.scale = None;
    }

    /// Capture before prepare_resize consumes a confirmed scale. The worker may
    /// use this only to identify stale pre-transition non-client measurements.
    pub(super) fn resize_dpi_transition(&self) -> Option<ResizeDpiTransition> {
        self.model
            .scale
            .filter(|scale| {
                matches!(self.model.phase, Phase::Managed)
                    && !self.model.preserve_external
                    && scale.before.geometry.dpi != scale.dpi
            })
            .map(|scale| ResizeDpiTransition {
                before: scale.before.geometry,
                device: scale.before.display.device,
                dpi: scale.dpi,
            })
    }

    /// Observe before queuing the worker. Until a completion/cancellation is
    /// reported, cleanup cannot restore placement ahead of the pending write.
    #[cfg(test)]
    pub(crate) fn prepare_resize(&mut self, size: [u32; 2]) -> Result<()> {
        ensure!(
            self.model.prepare_resize(observe(&self.target)?, size)? == ResizePreparation::Prepared,
            "test resize lost placement ownership"
        );
        Ok(())
    }

    /// Bind a planned move/size to this same retained root and work area before
    /// queueing. The worker revalidates this immutable plan before native entry.
    pub(super) fn prepare_resize_plan(
        &mut self,
        plan: &crate::native::ResizePlan,
    ) -> Result<ResizePreparation> {
        self.prepare_placement(plan, None)
    }

    pub(super) fn prepare_placement(
        &mut self,
        plan: &crate::native::ResizePlan,
        destination: Option<(crate::native::WorkArea, u32)>,
    ) -> Result<ResizePreparation> {
        let before = self.target.snapshot()?;
        ensure!(plan.matches_before(&before), ControlError::StateChanged);
        ensure!(
            crate::native::WorkArea::for_window(&self.target)? == plan.area,
            "viewport work area changed before preparation"
        );
        let current = observe(&self.target)?;
        ensure!(
            plan.matches_before(&self.target.snapshot()?),
            ControlError::StateChanged
        );
        ensure!(
            current.geometry.window == before.window
                && current.geometry.client == before.client
                && current.geometry.dpi == before.dpi
                && current.display.device == plan.area.device
                && current.bounds == plan.area.bounds
                && current.work == plan.area.work,
            "viewport placement sample changed before preparation"
        );
        let prepared = self.model.prepare_resize(current, plan.requested)?;
        if prepared == ResizePreparation::PreservedExternal {
            return Ok(prepared);
        }
        let resize = self.model.resize.as_mut().expect("prepared resize");
        resize.size = plan.client;
        resize.submitted = Some(plan.outer);
        let area = destination.map_or(plan.area, |(area, _)| area);
        resize.work_area = Some([area.bounds, area.work]);
        resize.destination = destination.map(|(area, dpi)| Display {
            device: area.device,
            dpi,
        });
        Ok(ResizePreparation::Prepared)
    }

    pub(super) fn resize_plan_completed(&mut self, applied: super::viewport_resize::ResizeReceipt) {
        if let Some(resize) = &mut self.model.resize {
            resize.submitted = Some(applied.submitted);
            resize.size = applied.client;
            resize.completion = ResizeCompletion::Succeeded;
            resize.measured = applied.measured;
        }
    }

    /// Only after successful return from the synchronous native write; not on
    /// queue acceptance or a timeout. An optional immediate worker measurement
    /// can identify native clamping, but cleanup must still read back that exact
    /// geometry and independently validate anchor, window state and display.
    pub(crate) fn resize_completed(&mut self, measured: Option<PlacementGeometry>) {
        self.model
            .resize_completed(ResizeCompletion::Succeeded, measured);
    }

    /// Native execution has returned with an error, so no future write remains.
    /// This cannot authorize adopting changed geometry as our successful write.
    pub(crate) fn resize_failed(&mut self) {
        self.model.resize_completed(ResizeCompletion::Failed, None);
    }

    /// Only for submit failure or a worker acknowledgement proving no write.
    pub(crate) fn cancel_resize(&mut self) {
        self.model.resize = None;
    }

    /// Commit both native readers' shared observation, including APP clamping.
    pub(super) fn record_applied_mode(
        &mut self,
        measured: &super::window_mode::native::Observation,
    ) -> Result<()> {
        ensure!(
            measured.matches_snapshot(&self.target.snapshot()?),
            ControlError::StateChanged
        );
        let current = observe(&self.target)?;
        ensure!(
            measured.matches_snapshot(&self.target.snapshot()?),
            ControlError::StateChanged
        );
        self.model.record_applied(current)
    }

    /// Finish a request for which no resize entered native execution (including
    /// fixed, maximized and no-op roots). A readback is not proof of our write:
    /// preserve an unowned placement instead of adopting it as managed geometry.
    pub(super) fn record_unwritten_mode(
        &mut self,
        measured: &super::window_mode::native::Observation,
        native_mode_owned: bool,
    ) -> Result<ResizePreparation> {
        ensure!(
            measured.matches_snapshot(&self.target.snapshot()?),
            ControlError::StateChanged
        );
        let current = observe(&self.target)?;
        ensure!(
            measured.matches_snapshot(&self.target.snapshot()?),
            ControlError::StateChanged
        );
        self.model.record_unwritten(current, native_mode_owned)
    }

    pub(crate) fn freeze_restore(
        &mut self,
        mut same_login_authorized: impl FnMut() -> Result<bool>,
    ) -> Result<RestoreStatus> {
        if let Some(status) = self.model.authority(same_login_authorized()) {
            return Ok(status);
        }
        if let Phase::Finished(status) = self.model.phase {
            return Ok(status);
        }
        match self.read()? {
            Ok(current) => Ok(self.model.freeze(current)),
            Err(status) => Ok(status),
        }
    }

    /// Call only after observing the exact original display configuration,
    /// including fallback resolution, not merely setter success. Pending(Display)
    /// waits for native monitor/HWND DPI (only when an owned display rollback is
    /// active); Pending(Observation) retries a read only; Pending(NativeWrite)
    /// waits up to RESTORE_WAIT_TIMEOUT for the single posted write, then
    /// finishes cleanly as PreservedExternal if the app clamped or declined it.
    pub(crate) fn restore_after_display(
        &mut self,
        expect_display_rollback: bool,
        mut same_login_authorized: impl FnMut() -> Result<bool>,
    ) -> Result<RestoreStatus> {
        if let Some(status) = self.model.authority(same_login_authorized()) {
            self.restore_wait_deadline = None;
            self.display_wait_deadline = None;
            return Ok(status);
        }
        if let Phase::Finished(status) = self.model.phase {
            self.restore_wait_deadline = None;
            self.display_wait_deadline = None;
            return Ok(status);
        }
        let current = match self.read()? {
            Ok(value) => value,
            Err(status) => return Ok(status),
        };
        match self
            .model
            .decide_with_display_rollback(current, expect_display_rollback)?
        {
            Decision::Status(RestoreStatus::Pending(PendingReason::NativeWrite)) => {
                let now = Instant::now();
                let deadline = *self
                    .restore_wait_deadline
                    .get_or_insert_with(|| now + RESTORE_WAIT_TIMEOUT);
                if now >= deadline {
                    self.restore_wait_deadline = None;
                    self.display_wait_deadline = None;
                    crate::diagnostic!(
                        "placement restore write did not match original within {:?}; preserving actual geometry: original={:?} current={:?}",
                        RESTORE_WAIT_TIMEOUT,
                        self.model.original.geometry,
                        current.geometry
                    );
                    return Ok(self.model.finish(RestoreStatus::PreservedExternal));
                }
                Ok(RestoreStatus::Pending(PendingReason::NativeWrite))
            }
            Decision::Status(RestoreStatus::Pending(PendingReason::Display)) => {
                let now = Instant::now();
                let deadline = *self
                    .display_wait_deadline
                    .get_or_insert_with(|| now + RESTORE_DISPLAY_TIMEOUT);
                if now >= deadline {
                    self.restore_wait_deadline = None;
                    self.display_wait_deadline = None;
                    crate::diagnostic!(
                        "placement display rollback timed out after {:?}; preserving actual geometry: original_dpi={:?} current_dpi={:?}",
                        RESTORE_DISPLAY_TIMEOUT,
                        [
                            self.model.original.display.dpi,
                            self.model.original.geometry.dpi
                        ],
                        [current.display.dpi, current.geometry.dpi]
                    );
                    return Ok(self.model.finish(RestoreStatus::PreservedExternal));
                }
                Ok(RestoreStatus::Pending(PendingReason::Display))
            }
            Decision::Status(status) => {
                if !matches!(status, RestoreStatus::Pending(_)) {
                    self.restore_wait_deadline = None;
                    self.display_wait_deadline = None;
                }
                Ok(status)
            }
            Decision::Write {
                rectangle,
                keep_anchor,
            } => {
                let width = i32::try_from(rectangle.width()).context("original window width")?;
                let height = i32::try_from(rectangle.height()).context("original window height")?;
                ensure!(width > 0 && height > 0, "original window is empty");
                let _pixels = PhysicalPixels::new()?;
                // Recheck after deciding; no stale observation can authorize an
                // intervening lifetime/placement change.
                let latest = match self.read()? {
                    Ok(value) => value,
                    Err(status) => return Ok(status),
                };
                if !latest.ownership_matches(current) {
                    return Ok(RestoreStatus::Pending(PendingReason::Observation));
                }
                if let Some(status) = self.model.authority(same_login_authorized()) {
                    return Ok(status);
                }
                self.target.validate()?;
                // Set this before dispatch, including the error path. Native
                // failure never opens an implicit second-write budget.
                self.model.phase = Phase::Waiting;
                self.display_wait_deadline = None;
                self.restore_wait_deadline = Some(Instant::now() + RESTORE_WAIT_TIMEOUT);
                let mut flags =
                    SWP_ASYNCWINDOWPOS | SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOOWNERZORDER;
                if keep_anchor {
                    flags |= SWP_NOMOVE;
                }
                // SAFETY: exact retained target, physical coordinates, fresh
                // same-logon authority; ASYNC avoids waiting on another input
                // queue's window procedure. This host never attaches queues.
                unsafe {
                    SetWindowPos(
                        self.target.hwnd(),
                        None,
                        rectangle.left,
                        rectangle.top,
                        width,
                        height,
                        flags,
                    )
                }
                .context("queue original window placement")?;
                Ok(RestoreStatus::Pending(PendingReason::NativeWrite))
            }
        }
    }

    fn read(&mut self) -> Result<std::result::Result<Observation, RestoreStatus>> {
        let observed = observe(&self.target);
        #[cfg(test)]
        {
            // The native rollback oracles must report which retained write or
            // observation is pending. Use this existing read only; another
            // diagnostic snapshot must not change the observation sequence.
            let diagnostic = format!("model={:?}; observed={observed:?}", self.model);
            if self.last_restore_observation.as_ref() != Some(&diagnostic) {
                eprintln!("viewport placement restore observation: {diagnostic}");
                self.last_restore_observation = Some(diagnostic);
            }
        }
        match observed {
            Ok(value) => Ok(Ok(value)),
            Err(error) => match error.downcast_ref::<ControlError>() {
                Some(ControlError::StaleTarget) => {
                    Ok(Err(self.model.finish(RestoreStatus::Closed)))
                }
                Some(ControlError::StateChanged) => {
                    Ok(Err(RestoreStatus::Pending(PendingReason::Observation)))
                }
                _ => Err(error),
            },
        }
    }
}

fn mode_restore_ownership(current: Observation, frozen: Observation) -> bool {
    current.ownership_matches(frozen)
        || (current.display.device == frozen.display.device
            && current.same_state(frozen)
            && current.display.dpi != frozen.display.dpi
            && (current.position_matches_dpi_transition(frozen) || current.maximized))
}

struct PhysicalPixels(DPI_AWARENESS_CONTEXT);
impl PhysicalPixels {
    fn new() -> Result<Self> {
        // SAFETY: scoped change to the calling thread only.
        let previous =
            unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
        ensure!(
            !previous.0.is_null(),
            "enable physical placement coordinates"
        );
        Ok(Self(previous))
    }
}
impl Drop for PhysicalPixels {
    fn drop(&mut self) {
        // SAFETY: restore the previous context on the same thread.
        unsafe {
            SetThreadDpiAwarenessContext(self.0);
        }
    }
}

fn observe(target: &TrackedWindow) -> Result<Observation> {
    let _pixels = PhysicalPixels::new()?;
    let before = target.snapshot()?;
    let mut info = MONITORINFOEXW::default();
    info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
    let (mut x, mut y) = (0, 0);
    // SAFETY: borrowed monitor and correctly sized writable native structures.
    unsafe {
        let monitor = MonitorFromWindow(target.hwnd(), MONITOR_DEFAULTTONEAREST);
        GetMonitorInfoW(monitor, &mut info.monitorInfo).ok()?;
        GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut x, &mut y)?;
    }
    ensure!(x > 0 && x == y, "invalid monitor DPI for placement");
    let after = target.snapshot()?;
    if before != after {
        bail!(ControlError::StateChanged);
    }
    Ok(from_snapshot(
        &after,
        Display {
            device: info.szDevice,
            dpi: x,
        },
        info.monitorInfo.rcMonitor.into(),
        info.monitorInfo.rcWork.into(),
    ))
}

fn from_snapshot(
    value: &WindowSnapshot,
    display: Display,
    bounds: Rect,
    work: Rect,
) -> Observation {
    Observation {
        geometry: PlacementGeometry {
            window: value.window,
            client: value.client,
            dpi: value.dpi,
        },
        display,
        bounds,
        work,
        visible: value.visible,
        enabled: value.enabled,
        minimized: value.minimized,
        maximized: value.maximized,
        position_revision: value.position_revision,
        layout_revision: value.layout_revision,
        input_revision: value.input_revision,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    mod prewrite;

    fn original() -> Observation {
        Observation {
            geometry: PlacementGeometry {
                window: Rect {
                    left: -1200,
                    top: 100,
                    right: -400,
                    bottom: 700,
                },
                client: Rect {
                    left: -1192,
                    top: 131,
                    right: -408,
                    bottom: 692,
                },
                dpi: 96,
            },
            display: Display {
                device: [7; 32],
                dpi: 96,
            },
            bounds: Rect {
                left: -1920,
                top: 0,
                right: 0,
                bottom: 1080,
            },
            work: Rect {
                left: -1920,
                top: 0,
                right: 0,
                bottom: 1040,
            },
            visible: true,
            enabled: true,
            minimized: false,
            maximized: false,
            position_revision: 1,
            layout_revision: 1,
            input_revision: 1,
        }
    }

    fn adapted() -> Observation {
        let mut value = original();
        value.geometry.window.right = 0;
        value.geometry.client.right = -8;
        value.geometry.dpi = 144;
        value.display.dpi = 144;
        value.layout_revision += 1;
        value.input_revision += 1;
        value
    }

    fn frozen() -> PlacementModel {
        let mut model = PlacementModel::new(original()).unwrap();
        model.record_applied(adapted()).unwrap();
        assert_eq!(model.freeze(adapted()), RestoreStatus::Ready);
        model
    }

    #[test]
    fn mode_restore_rejects_same_shape_external_revision_without_a_dpi_return() {
        let baseline = original();
        assert!(mode_restore_ownership(baseline, baseline));
        for position in [false, true] {
            let mut away_and_back = baseline;
            if position {
                away_and_back.position_revision += 2;
            } else {
                away_and_back.layout_revision += 2;
            }
            assert!(!mode_restore_ownership(away_and_back, baseline));
        }
        let scaled = adapted();
        let mut returned = scaled;
        returned.display.dpi = 96;
        returned.geometry.dpi = 96;
        returned.layout_revision += 1;
        assert!(mode_restore_ownership(returned, scaled));
        returned.position_revision += 2;
        assert!(!mode_restore_ownership(returned, scaled));
    }

    fn resized(mut before: Observation, extra: i32) -> Observation {
        before.geometry.window.right += extra;
        before.geometry.client.right += extra;
        before.layout_revision += 1;
        before.input_revision += 1;
        before
    }

    fn client_size(value: Observation) -> [u32; 2] {
        [
            value.geometry.client.width(),
            value.geometry.client.height(),
        ]
    }

    fn assert_normal_restore(model: &mut PlacementModel, applied: Observation) {
        assert_eq!(model.freeze(applied), RestoreStatus::Ready);
        assert_eq!(
            model.decide(applied).unwrap(),
            Decision::Write {
                rectangle: original().geometry.window,
                keep_anchor: false,
            }
        );
        model.phase = Phase::Waiting;
        assert_eq!(
            model.decide(original()).unwrap(),
            Decision::Status(RestoreStatus::Restored)
        );
    }

    #[test]
    fn completed_resize_with_unavailable_postwrite_snapshot_retains_original_restore() {
        let mut model = PlacementModel::new(original()).unwrap();
        let applied = resized(original(), 200);
        model
            .prepare_resize(original(), client_size(applied))
            .unwrap();
        model.resize_completed(ResizeCompletion::Succeeded, None);
        // The first native post-write observation failed, so record_applied was
        // never called. The later exact read still belongs to this completed write.
        assert_normal_restore(&mut model, applied);
        assert_eq!(model.original, original());
    }

    fn translated_resize(
        model: &mut PlacementModel,
        before: Observation,
        dx: i32,
        dy: i32,
        measured: bool,
    ) -> Observation {
        let mut applied = resized(before, 100);
        for rect in [&mut applied.geometry.window, &mut applied.geometry.client] {
            rect.left += dx;
            rect.right += dx;
            rect.top += dy;
            rect.bottom += dy;
        }
        applied.position_revision += 1;
        model.prepare_resize(before, client_size(applied)).unwrap();
        let pending = model.resize.as_mut().unwrap();
        pending.submitted = Some(applied.geometry.window);
        pending.work_area = Some([before.bounds, before.work]);
        model.resize_completed(
            ResizeCompletion::Succeeded,
            measured.then_some(applied.geometry),
        );
        applied
    }

    #[test]
    fn cross_monitor_translation_matches_only_the_planned_display_and_work_area() {
        let before = original();
        let mut model = PlacementModel::new(before).unwrap();
        let mut landed = translated_resize(&mut model, before, 1920, 0, false);
        landed.display.device[0] += 1;
        landed.bounds = Rect {
            left: 1920,
            top: 0,
            right: 2944,
            bottom: 768,
        };
        landed.work = landed.bounds;
        let pending = model.resize.as_mut().unwrap();
        assert!(!pending.matches(landed));
        pending.destination = Some(landed.display);
        pending.work_area = Some([landed.bounds, landed.work]);
        assert!(pending.matches(landed));
        let mut changed = landed;
        changed.work.bottom -= 48;
        assert!(!pending.matches(changed));
        changed = landed;
        changed.display = before.display;
        assert!(!pending.matches(changed));
        model.record_applied(landed).unwrap();
    }

    #[test]
    fn planned_translation_keeps_original_through_repeat_resize_and_dpi_return() {
        for measured in [false, true] {
            let mut model = PlacementModel::new(original()).unwrap();
            let first = translated_resize(&mut model, original(), -100, -20, measured);
            model.record_applied(first).unwrap();
            model.begin_update(first).unwrap();
            let second = translated_resize(&mut model, first, -50, -10, measured);
            model.record_applied(second).unwrap();
            assert_eq!(model.original, original());
            assert_normal_restore(&mut model, second);
        }
        // A verified DPI return may reshape the translated window. Its frozen
        // translated anchor is still ours, so restore the original anchor too.
        let mut model = PlacementModel::new(original()).unwrap();
        model.record_applied(adapted()).unwrap();
        let moved = translated_resize(&mut model, adapted(), -100, -20, true);
        model.record_applied(moved).unwrap();
        assert_eq!(model.freeze(moved), RestoreStatus::Ready);
        let mut returned = moved;
        returned.display.dpi = 96;
        returned.geometry.dpi = 96;
        returned.geometry.window.right -= 100;
        returned.geometry.client.right -= 100;
        assert_eq!(
            model.decide(returned).unwrap(),
            Decision::Write {
                rectangle: original().geometry.window,
                keep_anchor: false
            }
        );
    }

    #[test]
    fn planned_translation_does_not_adopt_external_anchor_or_changed_work_area() {
        for change in 0..6 {
            let mut model = PlacementModel::new(original()).unwrap();
            let moved = translated_resize(&mut model, original(), -100, -20, true);
            let mut external = moved;
            match change {
                0 => {
                    external.geometry.window.left += 1;
                    external.geometry.window.right += 1;
                }
                1 => external.geometry.client.right -= 1,
                2 => external.work.bottom -= 1,
                3 => external.bounds.right -= 1,
                4 => external.display.device[0] += 1,
                _ => external.maximized = true,
            }
            assert!(model.record_applied(external).is_err());
            assert_eq!(model.freeze(external), RestoreStatus::PreservedExternal);
        }
        let mut model = PlacementModel::new(original()).unwrap();
        let moved = translated_resize(&mut model, original(), -100, -20, true);
        model.record_applied(moved).unwrap();
        let mut external = moved;
        external.geometry.window.left -= 20;
        external.geometry.window.right -= 20;
        external.geometry.client.left -= 20;
        external.geometry.client.right -= 20;
        external.position_revision += 1;
        model.begin_update(external).unwrap();
        assert_eq!(
            model.original, external,
            "new request preserves intervening external move"
        );
        assert!(!model.translated);
    }

    #[test]
    fn translated_write_retains_pending_and_only_the_last_successful_receipt() {
        let mut model = PlacementModel::new(original()).unwrap();
        let moved = translated_resize(&mut model, original(), -100, -20, true);
        model.resize.as_mut().unwrap().completion = ResizeCompletion::Pending;
        assert_eq!(
            model.freeze(moved),
            RestoreStatus::Pending(PendingReason::NativeWrite)
        );
        // A later correction failure must retain this first successful receipt,
        // never manufacture ownership for the second requested rectangle.
        model.resize_completed(ResizeCompletion::Succeeded, Some(moved.geometry));
        assert_normal_restore(&mut model, moved);
        let mut model = PlacementModel::new(original()).unwrap();
        let moved = translated_resize(&mut model, original(), -100, -20, false);
        let mut unmeasured_clamp = moved;
        unmeasured_clamp.geometry.window.right -= 1;
        unmeasured_clamp.geometry.client.right -= 1;
        assert!(model.record_applied(unmeasured_clamp).is_err());
        assert_eq!(
            model.freeze(unmeasured_clamp),
            RestoreStatus::PreservedExternal
        );
    }

    #[test]
    fn queued_resize_never_adopts_an_external_matching_size_and_cancel_removes_intent() {
        let mut model = PlacementModel::new(original()).unwrap();
        let applied = resized(original(), 200);
        model
            .prepare_resize(original(), client_size(applied))
            .unwrap();
        assert_eq!(
            model.freeze(applied),
            RestoreStatus::Pending(PendingReason::NativeWrite)
        );
        assert!(model.record_applied(applied).is_err());
        assert!(model.resize.is_some());
        // Mirrors cancel_resize after a proof that native execution never began.
        model.resize = None;
        assert_eq!(model.freeze(applied), RestoreStatus::PreservedExternal);
    }

    #[test]
    fn returned_failure_is_not_future_work_or_proof_of_a_matching_resize() {
        let applied = resized(original(), 200);
        for changed in [false, true] {
            let mut model = PlacementModel::new(original()).unwrap();
            model
                .prepare_resize(original(), client_size(applied))
                .unwrap();
            model.resize_completed(ResizeCompletion::Failed, None);
            assert_eq!(
                model.freeze(if changed { applied } else { original() }),
                if changed {
                    RestoreStatus::PreservedExternal
                } else {
                    RestoreStatus::Ready
                }
            );
            assert_eq!(
                model.decide(original()).unwrap(),
                Decision::Status(if changed {
                    RestoreStatus::PreservedExternal
                } else {
                    RestoreStatus::Restored
                })
            );
        }
    }

    #[test]
    fn successful_unrecorded_resize_rejects_other_anchor_state_display_dpi_or_size() {
        let applied = resized(original(), 200);
        for change in 0..6 {
            let mut model = PlacementModel::new(original()).unwrap();
            model
                .prepare_resize(original(), client_size(applied))
                .unwrap();
            model.resize_completed(ResizeCompletion::Succeeded, None);
            let mut outside = applied;
            match change {
                0 => outside.geometry.window.left += 1,
                1 => outside.maximized = true,
                2 => outside.display.device[0] += 1,
                3 => outside.display.dpi = 144,
                4 => outside.geometry.dpi = 144,
                _ => outside.geometry.client.right -= 1,
            }
            assert_eq!(model.freeze(outside), RestoreStatus::PreservedExternal);
            assert_eq!(
                model.decide(original()).unwrap(),
                Decision::Status(RestoreStatus::PreservedExternal)
            );
        }
    }

    #[test]
    fn recorded_success_can_accept_native_clamping_without_reusing_the_pending_target() {
        let mut model = PlacementModel::new(original()).unwrap();
        model
            .prepare_resize(original(), client_size(resized(original(), 300)))
            .unwrap();
        model.resize_completed(ResizeCompletion::Succeeded, None);
        let clamped = resized(original(), 100);
        model.record_applied(clamped).unwrap();
        assert!(model.resize.is_none() && model.scale.is_none());
        assert_normal_restore(&mut model, clamped);
    }

    #[test]
    fn planned_same_anchor_unmeasured_clamp_keeps_active_semantics_but_not_freeze_guessing() {
        let requested = resized(original(), 300);
        let clamped = resized(original(), 100);
        for record in [false, true] {
            let mut model = PlacementModel::new(original()).unwrap();
            model
                .prepare_resize(original(), client_size(requested))
                .unwrap();
            let pending = model.resize.as_mut().unwrap();
            pending.submitted = Some(requested.geometry.window);
            pending.work_area = Some([original().bounds, original().work]);
            model.resize_completed(ResizeCompletion::Succeeded, None);
            if record {
                model.record_applied(clamped).unwrap();
                assert_normal_restore(&mut model, clamped);
            } else {
                assert_eq!(model.freeze(clamped), RestoreStatus::PreservedExternal);
            }
        }
        let mut model = PlacementModel::new(original()).unwrap();
        let moved = translated_resize(&mut model, original(), -100, -20, false);
        let mut wrong_frame = moved;
        // Same planned anchor and client extent cannot stand in for the exact
        // submitted outer rectangle when no measured readback was available.
        wrong_frame.geometry.window.right += 1;
        assert!(model.record_applied(wrong_frame).is_err());
        assert_eq!(model.freeze(wrong_frame), RestoreStatus::PreservedExternal);
    }

    #[test]
    fn successful_unrecorded_resize_accepts_exact_worker_measured_clamping() {
        let mut model = PlacementModel::new(original()).unwrap();
        model
            .prepare_resize(original(), client_size(resized(original(), 300)))
            .unwrap();
        let clamped = resized(original(), 60);
        model.resize_completed(ResizeCompletion::Succeeded, Some(clamped.geometry));
        assert_normal_restore(&mut model, clamped);
        assert_eq!(model.original, original());
        assert!(model.resize.is_none());
    }

    #[test]
    fn unmeasured_clamped_resize_never_infers_success_from_a_different_extent() {
        let mut model = PlacementModel::new(original()).unwrap();
        model
            .prepare_resize(original(), client_size(resized(original(), 300)))
            .unwrap();
        model.resize_completed(ResizeCompletion::Succeeded, None);
        assert_eq!(
            model.freeze(resized(original(), 60)),
            RestoreStatus::PreservedExternal
        );
    }

    #[test]
    fn measured_clamp_cannot_adopt_a_later_external_resize_to_the_requested_extent() {
        let mut model = PlacementModel::new(original()).unwrap();
        let requested = resized(original(), 300);
        model
            .prepare_resize(original(), client_size(requested))
            .unwrap();
        let measured = resized(original(), 60);
        model.resize_completed(ResizeCompletion::Succeeded, Some(measured.geometry));
        // All anchor/state/display checks still match. Known native clamping
        // rules out the request size as evidence for this completed write.
        assert!(model.record_applied(requested).is_err());
        assert_eq!(model.managed, original());
        assert!(
            model.resize.is_some(),
            "keep completion evidence for retirement"
        );
        assert_eq!(model.freeze(requested), RestoreStatus::PreservedExternal);
    }

    #[test]
    fn measured_resize_can_record_only_the_exact_native_readback() {
        let measured = resized(original(), 60);
        let mut model = PlacementModel::new(original()).unwrap();
        model
            .prepare_resize(original(), client_size(resized(original(), 300)))
            .unwrap();
        model.resize_completed(ResizeCompletion::Succeeded, Some(measured.geometry));
        model.record_applied(measured).unwrap();
        assert!(model.resize.is_none());
        assert_normal_restore(&mut model, measured);
    }

    #[test]
    fn measured_resize_still_requires_exact_geometry_anchor_state_and_display() {
        let measured = resized(original(), 60);
        for change in 0..9 {
            let mut model = PlacementModel::new(original()).unwrap();
            model
                .prepare_resize(original(), client_size(resized(original(), 300)))
                .unwrap();
            model.resize_completed(ResizeCompletion::Succeeded, Some(measured.geometry));
            let mut outside = measured;
            match change {
                0 => outside.geometry.window.right += 1,
                1 => outside.geometry.client.right += 1,
                2 => outside.geometry.client.left += 1,
                3 => outside.geometry.window.left += 1,
                4 => outside.geometry.dpi = 120,
                5 => outside.display.dpi = 120,
                6 => outside.display.device[0] += 1,
                7 => outside.maximized = true,
                _ => outside.visible = false,
            }
            assert!(model.record_applied(outside).is_err());
            assert!(model.resize.is_some());
            assert_eq!(model.freeze(outside), RestoreStatus::PreservedExternal);
            assert_eq!(
                model.decide(measured).unwrap(),
                Decision::Status(RestoreStatus::PreservedExternal)
            );
        }
    }

    #[test]
    fn a_measurement_never_substitutes_for_successful_native_completion() {
        let measured = resized(original(), 60);
        for completion in [ResizeCompletion::Pending, ResizeCompletion::Failed] {
            let mut model = PlacementModel::new(original()).unwrap();
            model
                .prepare_resize(original(), client_size(resized(original(), 300)))
                .unwrap();
            model.resize_completed(completion, Some(measured.geometry));
            assert_eq!(
                model.freeze(measured),
                match completion {
                    ResizeCompletion::Pending => RestoreStatus::Pending(PendingReason::NativeWrite),
                    ResizeCompletion::Failed => RestoreStatus::PreservedExternal,
                    ResizeCompletion::Succeeded => unreachable!(),
                }
            );
        }
    }

    #[test]
    fn unrecorded_exact_scale_transition_can_restore_same_anchor_after_display_rollback() {
        let mut model = PlacementModel::new(original()).unwrap();
        model.begin_scale(original(), 144).unwrap();
        assert_eq!(model.freeze(adapted()), RestoreStatus::Ready);
        let restored_display = resized(original(), 40);
        assert_eq!(
            model.decide(restored_display).unwrap(),
            Decision::Write {
                rectangle: original().geometry.window,
                keep_anchor: true,
            }
        );
        model.phase = Phase::Waiting;
        assert_eq!(
            model.decide(original()).unwrap(),
            Decision::Status(RestoreStatus::Restored)
        );
    }

    #[test]
    fn unrecorded_scale_does_not_adopt_other_display_anchor_or_window_state() {
        for change in 0..3 {
            let mut model = PlacementModel::new(original()).unwrap();
            model.begin_scale(original(), 144).unwrap();
            let mut outside = adapted();
            match change {
                0 => outside.display.device[0] += 1,
                1 => outside.geometry.window.top += 1,
                _ => outside.minimized = true,
            }
            assert!(model.record_applied(outside).is_err());
            assert!(
                model.scale.is_some(),
                "failed observation keeps the pending scale marker"
            );
            assert_eq!(model.freeze(outside), RestoreStatus::PreservedExternal);
        }
    }

    fn failed_scale_after_resize() -> (PlacementModel, Observation, Observation) {
        let mut model = PlacementModel::new(original()).unwrap();
        let before_hint = resized(original(), -80);
        model.record_applied(before_hint).unwrap();
        model.begin_scale(before_hint, 128).unwrap();
        let mut unconfirmed = resized(before_hint, 200);
        unconfirmed.display.dpi = 120;
        unconfirmed.geometry.dpi = 120;
        (model, before_hint, unconfirmed)
    }

    #[test]
    fn failed_scale_exact_round_trip_restores_the_earlier_confirmed_resize() {
        let (mut model, before_hint, unconfirmed) = failed_scale_after_resize();
        assert!(model.record_applied(unconfirmed).is_err());
        assert_eq!(model.freeze(unconfirmed), RestoreStatus::Ready);
        assert_eq!(model.original, original());
        assert_eq!(model.managed, before_hint, "never adopt unconfirmed scale");
        assert_eq!(
            model.decide(unconfirmed).unwrap(),
            Decision::Status(RestoreStatus::Pending(PendingReason::Display))
        );
        let mut returned = before_hint;
        returned.layout_revision += 2;
        returned.input_revision += 8;
        assert_eq!(
            model.decide(returned).unwrap(),
            Decision::Write {
                rectangle: original().geometry.window,
                keep_anchor: false,
            }
        );
        model.phase = Phase::Waiting;
        assert_eq!(
            model.decide(returned).unwrap(),
            Decision::Status(RestoreStatus::Pending(PendingReason::NativeWrite))
        );
        assert_eq!(
            model.decide(original()).unwrap(),
            Decision::Status(RestoreStatus::Restored)
        );
    }

    #[test]
    fn failed_scale_exact_round_trip_retains_prior_owned_translation() {
        for altered_return in [false, true] {
            let mut model = PlacementModel::new(original()).unwrap();
            let translated = translated_resize(&mut model, original(), -100, -20, true);
            model.record_applied(translated).unwrap();
            model.begin_scale(translated, 128).unwrap();
            let mut unconfirmed = resized(translated, 200);
            unconfirmed.display.dpi = 120;
            unconfirmed.geometry.dpi = 120;
            assert!(model.record_applied(unconfirmed).is_err());
            assert_eq!(model.freeze(unconfirmed), RestoreStatus::Ready);
            assert_eq!(model.managed, translated);
            assert_eq!(model.original, original());
            assert_eq!(
                model.decide(unconfirmed).unwrap(),
                Decision::Status(RestoreStatus::Pending(PendingReason::Display))
            );
            let mut returned = translated;
            returned.layout_revision += 2;
            returned.input_revision += 8;
            if altered_return {
                returned.geometry.client.right -= 1;
                assert_eq!(
                    model.decide(returned).unwrap(),
                    Decision::Status(RestoreStatus::PreservedExternal)
                );
            } else {
                assert_eq!(
                    model.decide(returned).unwrap(),
                    Decision::Write {
                        rectangle: original().geometry.window,
                        keep_anchor: false
                    }
                );
            }
        }
    }

    #[test]
    fn failed_scale_translation_gate_rejects_external_movement_and_unowned_baseline() {
        for change in 0..4 {
            let mut model = PlacementModel::new(original()).unwrap();
            let translated = translated_resize(&mut model, original(), -100, -20, true);
            model.record_applied(translated).unwrap();
            model.begin_scale(translated, 128).unwrap();
            let mut unconfirmed = resized(translated, 200);
            unconfirmed.display.dpi = 120;
            unconfirmed.geometry.dpi = 120;
            match change {
                0 => {
                    unconfirmed.geometry.window.left -= 1;
                    unconfirmed.geometry.window.right -= 1;
                }
                1 => unconfirmed.position_revision += 2,
                2 => model.translated = false,
                _ => model.managed.layout_revision += 1,
            }
            assert_eq!(model.freeze(unconfirmed), RestoreStatus::PreservedExternal);
        }
    }

    #[test]
    fn managed07_observed_inset_transition_keeps_the_original_placement_recoverable() {
        // These first three geometries/revisions are the actual managed-07
        // WindowOpened/WindowChanged records. The rollback snapshot below is
        // the exact readback required by this model, not a claimed native pass.
        let mut initial = original();
        initial.geometry.window = Rect {
            left: 120,
            top: 100,
            right: 1020,
            bottom: 820,
        };
        initial.geometry.client = Rect {
            left: 128,
            top: 131,
            right: 1012,
            bottom: 812,
        };
        initial.input_revision = 42;
        let mut before_hint = initial;
        before_hint.geometry.window = Rect {
            left: 120,
            top: 100,
            right: 936,
            bottom: 699,
        };
        before_hint.geometry.client = Rect {
            left: 128,
            top: 131,
            right: 928,
            bottom: 691,
        };
        before_hint.layout_revision = 2;
        before_hint.input_revision = 55;
        let mut scaled = before_hint;
        scaled.geometry.window = Rect {
            left: 120,
            top: 100,
            right: 1140,
            bottom: 849,
        };
        scaled.geometry.client = Rect {
            left: 129,
            top: 138,
            right: 1131,
            bottom: 840,
        };
        scaled.geometry.dpi = 120;
        scaled.display.dpi = 120;
        scaled.position_revision = 2;
        scaled.layout_revision = 3;
        scaled.input_revision = 139;
        for extra_position_change in 0..3 {
            let mut model = PlacementModel::new(initial).unwrap();
            model.record_applied(before_hint).unwrap();
            model.begin_scale(before_hint, 128).unwrap();
            let mut observed_scale = scaled;
            if extra_position_change == 1 {
                observed_scale.position_revision += 1;
                assert_eq!(
                    model.freeze(observed_scale),
                    RestoreStatus::PreservedExternal
                );
                continue;
            }
            assert_eq!(model.freeze(observed_scale), RestoreStatus::Ready);
            assert_eq!(
                model.decide(observed_scale).unwrap(),
                Decision::Status(RestoreStatus::Pending(PendingReason::Display))
            );
            let mut returned = before_hint;
            returned.position_revision = 3 + u64::from(extra_position_change == 2);
            returned.layout_revision = 4;
            returned.input_revision = 160;
            if extra_position_change == 2 {
                assert_eq!(
                    model.decide(returned).unwrap(),
                    Decision::Status(RestoreStatus::PreservedExternal)
                );
                continue;
            }
            assert_eq!(
                model.decide(returned).unwrap(),
                Decision::Write {
                    rectangle: initial.geometry.window,
                    keep_anchor: false
                }
            );
            model.phase = Phase::Waiting;
            let mut restored = initial;
            restored.position_revision = returned.position_revision;
            restored.layout_revision = returned.layout_revision + 1;
            assert_eq!(
                model.decide(restored).unwrap(),
                Decision::Status(RestoreStatus::Restored)
            );
            assert_eq!(
                [
                    restored.geometry.client.width(),
                    restored.geometry.client.height()
                ],
                [884, 681]
            );
        }
    }

    #[test]
    fn failed_scale_freeze_rejects_external_movement_state_or_display_evidence() {
        for change in 0..8 {
            let (mut model, _, mut unconfirmed) = failed_scale_after_resize();
            match change {
                0 => unconfirmed.geometry.window.left += 1,
                1 => unconfirmed.position_revision += 1, // observed move and return
                2 => unconfirmed.display.device[0] += 1,
                3 => unconfirmed.minimized = true,
                4 => unconfirmed.maximized = true,
                5 => unconfirmed.visible = false,
                6 => model.preserve_external = true,
                _ => unconfirmed.display.dpi = original().display.dpi,
            }
            assert_eq!(model.freeze(unconfirmed), RestoreStatus::PreservedExternal);
            assert_eq!(
                model.decide(original()).unwrap(),
                Decision::Status(RestoreStatus::PreservedExternal)
            );
        }
    }

    #[test]
    fn failed_scale_requires_the_pre_hint_managed_state_to_be_on_original_display() {
        for change in 0..3 {
            let mut model = PlacementModel::new(original()).unwrap();
            let mut before_hint = resized(original(), -80);
            match change {
                0 => before_hint.display.dpi = 144,
                1 => before_hint.geometry.dpi = 144,
                _ => before_hint.display.device[0] += 1,
            }
            model.record_applied(before_hint).unwrap();
            model.begin_scale(before_hint, 128).unwrap();
            let mut unconfirmed = resized(before_hint, 200);
            unconfirmed.display.dpi = 120;
            unconfirmed.geometry.dpi = 120;
            assert_eq!(model.freeze(unconfirmed), RestoreStatus::PreservedExternal);
        }
    }

    #[test]
    fn failed_scale_rollback_rejects_any_nonexact_managed_geometry_or_movement() {
        for change in 0..8 {
            let (mut model, mut returned, unconfirmed) = failed_scale_after_resize();
            assert_eq!(model.freeze(unconfirmed), RestoreStatus::Ready);
            match change {
                0 => returned.geometry.window.right += 1,
                1 => returned.geometry.client.right += 1,
                2 => returned.geometry.client.left += 1,
                3 => returned.geometry.window.top += 1,
                4 => returned.position_revision += 1,
                5 => returned.maximized = true,
                6 => returned.display.device[0] += 1,
                _ => returned = original(), // not the pre-hint managed rectangle
            }
            assert_eq!(
                model.decide(returned).unwrap(),
                Decision::Status(RestoreStatus::PreservedExternal)
            );
            assert_eq!(
                model.decide(original()).unwrap(),
                Decision::Status(RestoreStatus::PreservedExternal),
                "a later matching observation cannot renew the write budget"
            );
        }
    }

    #[test]
    fn cancelled_scale_preparation_cannot_adopt_a_later_external_dpi_change() {
        let mut model = PlacementModel::new(original()).unwrap();
        model.begin_scale(original(), 144).unwrap();
        // Mirrors cancel_scale, only after proof that no hint was submitted.
        model.scale = None;
        assert_eq!(model.freeze(adapted()), RestoreStatus::PreservedExternal);
        assert_eq!(
            model.decide(original()).unwrap(),
            Decision::Status(RestoreStatus::PreservedExternal)
        );
    }

    #[test]
    fn resize_after_observed_scale_keeps_the_pre_adaptation_restore_baseline() {
        let mut model = PlacementModel::new(original()).unwrap();
        model.begin_scale(original(), 144).unwrap();
        let applied = resized(adapted(), 100);
        model
            .prepare_resize(adapted(), client_size(applied))
            .unwrap();
        assert!(model.scale.is_none());
        assert_eq!(model.original, original());
        model.resize_completed(ResizeCompletion::Succeeded, None);
        assert_eq!(model.freeze(applied), RestoreStatus::Ready);
        let restored_display = resized(original(), 20);
        assert_eq!(
            model.decide(restored_display).unwrap(),
            Decision::Write {
                rectangle: original().geometry.window,
                keep_anchor: true,
            }
        );
        model.phase = Phase::Waiting;
        assert_eq!(
            model.decide(original()).unwrap(),
            Decision::Status(RestoreStatus::Restored)
        );
    }

    #[test]
    fn corrected_dpi_resize_restores_original_and_rejects_later_external_geometry() {
        let original = original();
        let mut prewrite = original;
        // HWND/monitor DPI can arrive before the old client insets settle.
        prewrite.geometry.dpi = 144;
        prewrite.display.dpi = 144;
        prewrite.layout_revision += 1;
        let mut corrected = prewrite;
        corrected.geometry.window.right = corrected.geometry.window.left + 838;
        corrected.geometry.window.bottom = corrected.geometry.window.top + 608;
        corrected.geometry.client = Rect {
            left: corrected.geometry.window.left + 11,
            top: corrected.geometry.window.top + 45,
            right: corrected.geometry.window.right - 11,
            bottom: corrected.geometry.window.bottom - 11,
        };
        corrected.position_revision += 1;
        corrected.layout_revision += 2;
        corrected.input_revision += 3;
        for external in [false, true] {
            let mut model = PlacementModel::new(original).unwrap();
            model.begin_scale(original, 144).unwrap();
            model.prepare_resize(prewrite, [816, 552]).unwrap();
            model.resize_completed(ResizeCompletion::Succeeded, Some(corrected.geometry));
            let mut observed = corrected;
            if external {
                observed.geometry.window.right += 1;
                observed.geometry.client.right += 1;
                observed.layout_revision += 1;
                assert!(model.record_applied(observed).is_err());
                assert_eq!(model.freeze(observed), RestoreStatus::PreservedExternal);
                continue;
            }
            model.record_applied(corrected).unwrap();
            assert_eq!(model.original, original);
            assert_eq!(model.freeze(corrected), RestoreStatus::Ready);
            assert_eq!(
                model.decide(corrected).unwrap(),
                Decision::Status(RestoreStatus::Pending(PendingReason::Display))
            );
            let mut returned = corrected;
            returned.display.dpi = 96;
            returned.geometry.dpi = 96;
            assert_eq!(
                model.decide(returned).unwrap(),
                Decision::Write {
                    rectangle: original.geometry.window,
                    keep_anchor: true
                }
            );
            model.phase = Phase::Waiting;
            assert_eq!(
                model.decide(original).unwrap(),
                Decision::Status(RestoreStatus::Restored)
            );
        }
    }

    #[test]
    fn freeze_before_display_change_rejects_external_move_size_and_event() {
        for change in 0..4 {
            let mut model = PlacementModel::new(original()).unwrap();
            model.record_applied(adapted()).unwrap();
            let mut outside = adapted();
            match change {
                0 => outside.geometry.window.left += 1,
                1 => outside.geometry.window.right += 1,
                2 => outside.layout_revision += 1,
                _ => outside.minimized = true,
            }
            assert_eq!(model.freeze(outside), RestoreStatus::PreservedExternal);
        }
    }

    #[test]
    fn monitor_and_late_hwnd_dpi_must_both_reach_the_original_value() {
        let mut model = frozen();
        assert_eq!(
            model.decide(adapted()).unwrap(),
            Decision::Status(RestoreStatus::Pending(PendingReason::Display))
        );
        let mut late = adapted();
        late.display = original().display;
        assert_eq!(
            model.decide(late).unwrap(),
            Decision::Status(RestoreStatus::Pending(PendingReason::Display))
        );
    }

    #[test]
    fn os_dpi_resize_can_restore_size_without_moving_anchor() {
        let mut model = frozen();
        let mut changed = original();
        changed.geometry.window.right += 30;
        changed.geometry.client.right += 23;
        changed.layout_revision += 2;
        changed.input_revision += 2;
        assert_eq!(
            model.decide(changed).unwrap(),
            Decision::Write {
                rectangle: original().geometry.window,
                keep_anchor: true
            }
        );
        model.phase = Phase::Waiting;
        assert_eq!(
            model.decide(changed).unwrap(),
            Decision::Status(RestoreStatus::Pending(PendingReason::NativeWrite))
        );
        assert_eq!(
            model.decide(original()).unwrap(),
            Decision::Status(RestoreStatus::Restored)
        );
    }

    #[test]
    fn dpi_transition_does_not_authorize_unknown_position_or_state_changes() {
        for change in 0..3 {
            let mut model = frozen();
            let mut changed = original();
            match change {
                0 => changed.geometry.window.left += 1,
                1 => changed.visible = false,
                _ => changed.maximized = true,
            }
            assert_eq!(
                model.decide(changed).unwrap(),
                Decision::Status(RestoreStatus::PreservedExternal)
            );
        }
    }

    #[test]
    fn resolution_only_restore_does_not_guess_the_reason_for_a_changed_anchor() {
        let mut applied = original();
        applied.geometry.window.right += 200;
        applied.geometry.client.right += 200;
        let mut shifted = applied;
        shifted.geometry.window.left += 20;
        shifted.geometry.client.left += 20;
        let mut model = PlacementModel::new(original()).unwrap();
        model.record_applied(applied).unwrap();
        model.freeze(applied);
        assert_eq!(
            model.decide(applied).unwrap(),
            Decision::Write {
                rectangle: original().geometry.window,
                keep_anchor: false
            }
        );
        assert_eq!(
            model.decide(shifted).unwrap(),
            Decision::Status(RestoreStatus::PreservedExternal)
        );
    }

    #[test]
    fn actual_clamped_managed_geometry_is_the_freeze_baseline() {
        let mut model = PlacementModel::new(original()).unwrap();
        let mut clamped = adapted();
        clamped.geometry.window.right -= 100;
        model.record_applied(clamped).unwrap();
        assert_eq!(model.freeze(clamped), RestoreStatus::Ready);
    }

    #[test]
    fn focus_enable_and_same_shape_events_do_not_rebaseline_or_prevent_restore() {
        let mut model = PlacementModel::new(original()).unwrap();
        model.record_applied(adapted()).unwrap();
        let mut focused = adapted();
        focused.input_revision += 4;
        focused.enabled = false;
        model.begin_update(focused).unwrap();
        assert_eq!(model.original, original());
        assert!(!model.preserve_external);
        assert_eq!(model.freeze(focused), RestoreStatus::Ready);
        let mut returned = original();
        returned.enabled = false;
        returned.input_revision += 8;
        assert_eq!(
            model.decide(returned).unwrap(),
            Decision::Status(RestoreStatus::Restored)
        );
    }

    #[test]
    fn maximized_windows_remain_read_only_across_display_changes() {
        let mut before = original();
        before.maximized = true;
        let mut model = PlacementModel::new(before).unwrap();
        let mut scaled = adapted();
        scaled.maximized = true;
        model.record_applied(scaled).unwrap();
        assert_eq!(model.freeze(scaled), RestoreStatus::Ready);
        let mut returned = before;
        returned.geometry.window.right += 1;
        assert_eq!(
            model.decide(returned).unwrap(),
            Decision::Status(RestoreStatus::PreservedMaximized)
        );
    }

    #[test]
    fn temporary_authority_observation_error_does_not_revoke_original_grant() {
        let mut model = frozen();
        assert_eq!(
            model.authority(Err(anyhow::anyhow!("observation unavailable"))),
            Some(RestoreStatus::Pending(PendingReason::Authority))
        );
        assert!(matches!(model.phase, Phase::Frozen(_)));
        assert_eq!(model.authority(Ok(true)), None);
        assert_eq!(
            model.authority(Ok(false)),
            Some(RestoreStatus::AuthorityLost)
        );
        assert_eq!(
            model.authority(Ok(true)),
            Some(RestoreStatus::AuthorityLost)
        );
    }

    #[test]
    fn new_request_rebaselines_external_move_only_on_original_display() {
        let mut model = PlacementModel::new(original()).unwrap();
        let mut moved = original();
        moved.geometry.window.left += 100;
        moved.geometry.window.right += 100;
        moved.geometry.client.left += 100;
        moved.geometry.client.right += 100;
        moved.position_revision += 1;
        model.begin_update(moved).unwrap();
        assert_eq!(model.original, moved);
        model.record_applied(adapted()).unwrap();
        let mut moved_adapted = adapted();
        moved_adapted.geometry.window.left += 10;
        model.begin_update(moved_adapted).unwrap();
        model.record_applied(adapted()).unwrap();
        assert_eq!(model.freeze(adapted()), RestoreStatus::PreservedExternal);
    }

    #[test]
    fn finished_or_waiting_state_never_reopens_a_native_write_budget() {
        for terminal in [
            RestoreStatus::AuthorityLost,
            RestoreStatus::Closed,
            RestoreStatus::PreservedExternal,
        ] {
            let mut model = frozen();
            model.finish(terminal);
            assert_eq!(
                model.decide(original()).unwrap(),
                Decision::Status(terminal)
            );
            assert!(model.record_applied(original()).is_err());
            assert!(model.begin_update(original()).is_err());
        }
        let mut model = frozen();
        model.phase = Phase::Waiting;
        let mut clamped = original();
        clamped.geometry.window.right += 10;
        assert_eq!(
            model.decide(clamped).unwrap(),
            Decision::Status(RestoreStatus::Pending(PendingReason::NativeWrite))
        );
    }

    #[test]
    fn twin_mode_without_display_rollback_preserves_external_instead_of_hanging_on_dpi() {
        let mut model = frozen();
        // With an owned per-window display rollback, wait for the original DPI.
        assert_eq!(
            model.decide_with_display_rollback(adapted(), true).unwrap(),
            Decision::Status(RestoreStatus::Pending(PendingReason::Display))
        );
        // Without a display rollback (session-wide twin displays), DPI will never
        // revert on detach; finish cleanly instead of wedging the session lease.
        assert_eq!(
            model
                .decide_with_display_rollback(adapted(), false)
                .unwrap(),
            Decision::Status(RestoreStatus::PreservedExternal)
        );
        assert_eq!(
            model
                .decide_with_display_rollback(original(), false)
                .unwrap(),
            Decision::Status(RestoreStatus::PreservedExternal)
        );
    }
}
