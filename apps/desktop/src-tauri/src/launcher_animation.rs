//! Vsync-paced native Windows DWM entrance and exit transitions for the
//! launcher window.
//!
//! Design invariants:
//! - Uses GPU-composited `WS_EX_LAYERED` (`LWA_ALPHA`) opacity + vertical
//!   `SetWindowPos(SWP_NOSIZE)` glide so WebView2 never reflows, native
//!   `DWMWCP_ROUND` corners and DWM shadow animate as one unified surface, and
//!   there is zero first-frame un-animated flash.
//! - Paced via `DwmFlush()` on a single idle-parked worker thread (0% CPU when
//!   idle; native 60/120/240 Hz refresh lock when animating) that posts
//!   coalesced `WM_APP_ANIM_STEP` ticks to the launcher UI thread.
//! - Focus and click-through are immediate: entering takes focus at t = 0 ms;
//!   exiting immediately enables `WS_EX_TRANSPARENT` and returns foreground to
//!   the prior window when dismissed explicitly (e.g. Esc) so typing and clicks
//!   never stall behind the fade-out.
//! - Interruptible in both directions (mid-exit re-open, mid-enter dismiss)
//!   and honors Windows' `SPI_GETCLIENTAREAANIMATION` reduced-motion setting.

use std::{
    sync::{
        Condvar, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicIsize, Ordering},
    },
    time::{Duration, Instant},
};
use windows::Win32::{
    Foundation::{COLORREF, HWND, LPARAM, RECT, WPARAM},
    Graphics::Dwm::{DWMWA_TRANSITIONS_FORCEDISABLED, DwmFlush, DwmSetWindowAttribute},
    UI::{
        HiDpi::GetDpiForWindow,
        WindowsAndMessaging::{
            GWL_EXSTYLE, GetForegroundWindow, GetWindowLongPtrW, GetWindowRect, IsIconic, IsWindow,
            IsWindowVisible, LWA_ALPHA, PostMessageW, SPI_GETCLIENTAREAANIMATION, SW_HIDE,
            SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER,
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SetForegroundWindow, SetLayeredWindowAttributes,
            SetWindowLongPtrW, SetWindowPos, ShowWindow, SystemParametersInfoW, WM_APP,
            WS_EX_LAYERED, WS_EX_TRANSPARENT,
        },
    },
};
use windows_core::BOOL;

pub(super) const WM_APP_ANIM_STEP: u32 = WM_APP + 0x41;

const ENTER_DURATION: Duration = Duration::from_millis(150);
const EXIT_DURATION: Duration = Duration::from_millis(110);
const MIN_INTERRUPTED_ENTER: Duration = Duration::from_millis(60);
const MIN_INTERRUPTED_EXIT: Duration = Duration::from_millis(45);
const ENTER_OFFSET_DIP: i32 = 10;
const EXIT_OFFSET_DIP: i32 = 6;

static CLICK_THROUGH: AtomicBool = AtomicBool::new(false);
static PREVIOUS_FOREGROUND: AtomicIsize = AtomicIsize::new(0);
static TICK_PENDING: AtomicBool = AtomicBool::new(false);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Idle,
    Entering,
    Exiting,
}

#[derive(Clone, Copy, Debug)]
struct AnimationTrack {
    phase: Phase,
    started_at: Instant,
    duration: Duration,
    start_alpha: u8,
    end_alpha: u8,
    anchor_x: i32,
    rest_y: i32,
    start_y: i32,
    end_y: i32,
    last_alpha: u8,
    last_y: i32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FrameSample {
    alpha: u8,
    y: i32,
    done: bool,
}

impl AnimationTrack {
    fn new_enter(
        now: Instant,
        anchor_x: i32,
        rest_y: i32,
        dpi: u32,
        from: Option<(u8, i32)>,
    ) -> Self {
        let enter_offset = scale_dip(ENTER_OFFSET_DIP, dpi);
        let (start_alpha, start_y, duration) = match from {
            Some((cur_alpha, cur_y)) => {
                let remaining = f32::from(255u8.saturating_sub(cur_alpha)) / 255.0;
                let ms = (ENTER_DURATION.as_millis() as f32 * remaining).round() as u64;
                (
                    cur_alpha,
                    cur_y,
                    Duration::from_millis(ms).max(MIN_INTERRUPTED_ENTER),
                )
            }
            None => (0, rest_y.saturating_add(enter_offset), ENTER_DURATION),
        };

        Self {
            phase: Phase::Entering,
            started_at: now,
            duration,
            start_alpha,
            end_alpha: 255,
            anchor_x,
            rest_y,
            start_y,
            end_y: rest_y,
            last_alpha: start_alpha,
            last_y: start_y,
        }
    }

    fn new_exit(now: Instant, anchor_x: i32, rest_y: i32, dpi: u32, from: (u8, i32)) -> Self {
        let exit_offset = scale_dip(EXIT_OFFSET_DIP, dpi);
        let (start_alpha, start_y) = from;
        let remaining = f32::from(start_alpha) / 255.0;
        let ms = (EXIT_DURATION.as_millis() as f32 * remaining).round() as u64;

        Self {
            phase: Phase::Exiting,
            started_at: now,
            duration: Duration::from_millis(ms).max(MIN_INTERRUPTED_EXIT),
            start_alpha,
            end_alpha: 0,
            anchor_x,
            rest_y,
            start_y,
            end_y: rest_y.saturating_add(exit_offset),
            last_alpha: start_alpha,
            last_y: start_y,
        }
    }

    fn sample(&self, now: Instant) -> FrameSample {
        let dur = self.duration.as_secs_f32();
        let t = if dur <= 0.0 {
            1.0
        } else {
            (now.saturating_duration_since(self.started_at).as_secs_f32() / dur).clamp(0.0, 1.0)
        };

        if t >= 1.0 {
            return FrameSample {
                alpha: self.end_alpha,
                y: self.end_y,
                done: true,
            };
        }

        let (p_alpha, p_pos) = match self.phase {
            Phase::Entering => (ease_out_cubic(t), ease_out_quart(t)),
            Phase::Exiting | Phase::Idle => (ease_out_cubic(t), ease_out_cubic(t)),
        };

        let alpha = lerp_f32(
            f32::from(self.start_alpha),
            f32::from(self.end_alpha),
            p_alpha,
        )
        .round()
        .clamp(0.0, 255.0) as u8;
        let y = lerp_f32(self.start_y as f32, self.end_y as f32, p_pos).round() as i32;

        FrameSample {
            alpha,
            y,
            done: false,
        }
    }
}

struct SharedState {
    generation: usize,
    phase: Phase,
    track: Option<AnimationTrack>,
    settled_alpha: u8,
    pacer_hwnd: isize,
    pacer_generation: usize,
    shutdown: bool,
}

impl Default for SharedState {
    fn default() -> Self {
        Self {
            generation: 0,
            phase: Phase::Idle,
            track: None,
            settled_alpha: 255,
            pacer_hwnd: 0,
            pacer_generation: 0,
            shutdown: false,
        }
    }
}

struct Animator {
    state: Mutex<SharedState>,
    wake: Condvar,
    thread_started: AtomicBool,
}

static ANIMATOR: OnceLock<Animator> = OnceLock::new();

fn animator() -> &'static Animator {
    ANIMATOR.get_or_init(|| Animator {
        state: Mutex::new(SharedState::default()),
        wake: Condvar::new(),
        thread_started: AtomicBool::new(false),
    })
}

fn ensure_pacer_thread() {
    let anim = animator();
    if anim.thread_started.swap(true, Ordering::AcqRel) {
        return;
    }

    let _ = std::thread::Builder::new()
        .name("anyremote-launcher-anim".into())
        .spawn(|| {
            let anim = animator();
            loop {
                let (hwnd_raw, generation) = {
                    let mut guard = anim.state.lock().unwrap_or_else(|e| e.into_inner());
                    while !guard.shutdown && guard.pacer_hwnd == 0 {
                        guard = anim.wake.wait(guard).unwrap_or_else(|e| e.into_inner());
                    }
                    if guard.shutdown {
                        break;
                    }
                    (guard.pacer_hwnd, guard.pacer_generation)
                };

                // Lock each frame step to DWM vertical sync (60/120/240 Hz).
                // Fall back to an 8 ms sleep if DWM composition is unavailable.
                // SAFETY: DwmFlush takes no pointers and waits for the next DWM frame.
                if unsafe { DwmFlush() }.is_err() {
                    std::thread::sleep(Duration::from_millis(8));
                }

                // Re-check whether this generation is still active after flush.
                let still_active = {
                    let guard = anim.state.lock().unwrap_or_else(|e| e.into_inner());
                    !guard.shutdown
                        && guard.pacer_hwnd == hwnd_raw
                        && guard.pacer_generation == generation
                };
                if !still_active {
                    continue;
                }

                if !TICK_PENDING.swap(true, Ordering::AcqRel) {
                    // SAFETY: posts a custom coalesced tick message to the launcher HWND;
                    // fails benignly if the window is closing concurrently.
                    let posted = unsafe {
                        PostMessageW(
                            Some(HWND(hwnd_raw as *mut _)),
                            WM_APP_ANIM_STEP,
                            WPARAM(generation),
                            LPARAM(0),
                        )
                    };
                    if posted.is_err() {
                        TICK_PENDING.store(false, Ordering::Release);
                    }
                }
            }
        });
}

fn ease_out_cubic(t: f32) -> f32 {
    let inv = 1.0 - t.clamp(0.0, 1.0);
    1.0 - inv * inv * inv
}

fn ease_out_quart(t: f32) -> f32 {
    let inv = 1.0 - t.clamp(0.0, 1.0);
    let sq = inv * inv;
    1.0 - sq * sq
}

fn lerp_f32(start: f32, end: f32, progress: f32) -> f32 {
    start + (end - start) * progress
}

fn scale_dip(dip: i32, dpi: u32) -> i32 {
    let dpi = i64::from(dpi.max(96));
    ((i64::from(dip) * dpi + 48) / 96) as i32
}

fn animations_enabled() -> bool {
    let mut enabled = BOOL(1);
    // SAFETY: queries Windows' user-wide "Animation effects" preference into a BOOL.
    let ok = unsafe {
        SystemParametersInfoW(
            SPI_GETCLIENTAREAANIMATION,
            0,
            Some((&raw mut enabled).cast()),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
    }
    .is_ok();
    !ok || enabled.as_bool()
}

/// Applies the launcher's required animation extended styles (`WS_EX_LAYERED`
/// always on; `WS_EX_TRANSPARENT` active only while click-through exit plays).
pub(super) fn apply_animation_ex_style(ex: isize) -> isize {
    let with_layered = ex | (WS_EX_LAYERED.0 as isize);
    if CLICK_THROUGH.load(Ordering::Acquire) {
        with_layered | (WS_EX_TRANSPARENT.0 as isize)
    } else {
        with_layered & !(WS_EX_TRANSPARENT.0 as isize)
    }
}

/// Called once on the UI thread during launcher initialization while hidden.
pub(super) fn initialize_hwnd(hwnd: HWND) {
    let disable = BOOL(1);
    // SAFETY: disables default Windows DWM show/hide zoom transitions on this
    // owned HWND so Settings and Search modes never double-animate.
    unsafe {
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_TRANSITIONS_FORCEDISABLED,
            (&raw const disable).cast(),
            size_of::<BOOL>() as u32,
        );
    }

    CLICK_THROUGH.store(false, Ordering::Release);
    sync_ex_style(hwnd);

    // Initialize the layered surface to opaque while still hidden so first
    // presentation never starts with an uninitialized layered buffer.
    // SAFETY: hwnd has WS_EX_LAYERED and belongs to this UI thread.
    unsafe {
        let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), 255, LWA_ALPHA);
    }
}

/// Captures the current foreground window before the launcher takes focus so
/// an explicit Esc/close dismiss can return focus immediately at exit frame 0.
pub(super) fn capture_previous_foreground(launcher_hwnd: HWND) {
    // SAFETY: read-only Win32 foreground window query.
    let fg = unsafe { GetForegroundWindow() };
    if !fg.0.is_null() && fg != launcher_hwnd {
        PREVIOUS_FOREGROUND.store(fg.0 as isize, Ordering::Release);
    }
}

/// Returns whether the launcher is currently visible and settled (not exiting).
pub(super) fn is_visible_and_settled(hwnd: HWND) -> bool {
    // SAFETY: read-only window visibility queries on the UI thread.
    let visible = unsafe { IsWindowVisible(hwnd).as_bool() && !IsIconic(hwnd).as_bool() };
    if !visible {
        return false;
    }
    let guard = animator().state.lock().unwrap_or_else(|e| e.into_inner());
    guard.phase == Phase::Idle && guard.settled_alpha == 255
}

/// Returns whether the launcher is currently visible and either settled or
/// animating into view (i.e. not hidden and not fading out).
pub(super) fn is_visible_or_entering(hwnd: HWND) -> bool {
    // SAFETY: read-only window visibility queries on the UI thread.
    let visible = unsafe { IsWindowVisible(hwnd).as_bool() && !IsIconic(hwnd).as_bool() };
    if !visible {
        return false;
    }
    let guard = animator().state.lock().unwrap_or_else(|e| e.into_inner());
    match guard.phase {
        Phase::Entering => true,
        Phase::Idle => guard.settled_alpha > 0,
        Phase::Exiting => false,
    }
}

/// Returns whether the launcher is currently running its fade-out animation.
pub(super) fn is_exiting(hwnd: HWND) -> bool {
    // SAFETY: read-only window visibility query on the UI thread.
    if !unsafe { IsWindowVisible(hwnd).as_bool() } {
        return false;
    }
    let guard = animator().state.lock().unwrap_or_else(|e| e.into_inner());
    guard.phase == Phase::Exiting
}

/// If `current_hwnd` (for example an invisible Remote taskbar anchor) briefly
/// received foreground during a toggle-off click, hand focus back to the
/// window that was active before the launcher opened.
pub(super) fn restore_previous_foreground(current_hwnd: HWND) {
    if current_hwnd.0.is_null() {
        return;
    }
    // SAFETY: foreground query and handoff from our own anchor window.
    unsafe {
        if GetForegroundWindow() == current_hwnd {
            let prev = HWND(PREVIOUS_FOREGROUND.swap(0, Ordering::AcqRel) as *mut _);
            if !prev.0.is_null()
                && prev != current_hwnd
                && IsWindow(Some(prev)).as_bool()
                && IsWindowVisible(prev).as_bool()
            {
                let _ = SetForegroundWindow(prev);
            }
        }
    }
}

/// Prepares the launcher HWND on its UI thread right BEFORE `ShowWindow(SW_SHOW)`
/// and returns whether an animated entrance track should start once shown.
pub(super) fn prepare_enter(
    hwnd: HWND,
    rest_x: i32,
    rest_y: i32,
    width: i32,
    height: i32,
    dpi: u32,
) -> Option<usize> {
    CLICK_THROUGH.store(false, Ordering::Release);
    sync_ex_style(hwnd);

    // SAFETY: read-only visibility query on the UI thread.
    let already_visible = unsafe { IsWindowVisible(hwnd).as_bool() && !IsIconic(hwnd).as_bool() };

    let mut guard = animator().state.lock().unwrap_or_else(|e| e.into_inner());
    let from = if already_visible {
        match guard.phase {
            Phase::Exiting | Phase::Entering => {
                let sample = guard
                    .track
                    .map(|t| t.sample(Instant::now()))
                    .unwrap_or(FrameSample {
                        alpha: guard.settled_alpha,
                        y: rest_y,
                        done: false,
                    });
                Some((sample.alpha, sample.y))
            }
            Phase::Idle if guard.settled_alpha == 255 => {
                // Already visible and fully open: just ensure final rest rect.
                drop(guard);
                // SAFETY: sizes/positions owned launcher HWND on UI thread.
                unsafe {
                    let _ = SetWindowPos(
                        hwnd,
                        None,
                        rest_x,
                        rest_y,
                        width,
                        height,
                        SWP_NOZORDER | SWP_NOACTIVATE,
                    );
                }
                return None;
            }
            Phase::Idle => Some((guard.settled_alpha, rest_y)),
        }
    } else {
        None
    };

    if !animations_enabled() {
        guard.generation = guard.generation.wrapping_add(1);
        guard.phase = Phase::Idle;
        guard.track = None;
        guard.settled_alpha = 255;
        guard.pacer_hwnd = 0;
        drop(guard);

        // SAFETY: snaps owned launcher HWND to opaque resting rect on UI thread.
        unsafe {
            let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), 255, LWA_ALPHA);
            let _ = SetWindowPos(
                hwnd,
                None,
                rest_x,
                rest_y,
                width,
                height,
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
        }
        return None;
    }

    guard.generation = guard.generation.wrapping_add(1);
    let generation = guard.generation;
    let track = AnimationTrack::new_enter(Instant::now(), rest_x, rest_y, dpi, from);
    let start_alpha = track.start_alpha;
    let start_y = track.start_y;
    guard.phase = Phase::Entering;
    guard.track = Some(track);
    guard.settled_alpha = start_alpha;
    guard.pacer_hwnd = 0;
    drop(guard);

    // Apply start frame (alpha = 0 when opening from hidden) BEFORE ShowWindow
    // so Windows never flashes an opaque un-animated frame.
    // SAFETY: updates layered alpha and position on owned launcher HWND on UI thread.
    unsafe {
        let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), start_alpha, LWA_ALPHA);
        let _ = SetWindowPos(
            hwnd,
            None,
            rest_x,
            start_y,
            width,
            height,
            SWP_NOZORDER | SWP_NOACTIVATE,
        );
    }

    Some(generation)
}

/// Starts vsync pacing for the prepared entrance `generation` right after
/// `window.show()` / `window.set_focus()` completes on the UI thread.
pub(super) fn begin_enter_pacing(hwnd: HWND, generation: usize) {
    ensure_pacer_thread();
    let anim = animator();
    let mut guard = anim.state.lock().unwrap_or_else(|e| e.into_inner());
    if guard.generation != generation || guard.phase != Phase::Entering {
        return;
    }
    if let Some(track) = &mut guard.track {
        // Reset animation clock right after ShowWindow + focus so the full
        // 150 ms curve plays cleanly without losing time to ShowWindow setup.
        track.started_at = Instant::now();
    }
    guard.pacer_hwnd = hwnd.0 as isize;
    guard.pacer_generation = generation;
    TICK_PENDING.store(false, Ordering::Release);
    anim.wake.notify_one();
}

/// Starts a click-through, focus-returning exit transition on the UI thread.
/// Returns `true` when the window is already hidden or was hidden immediately
/// (without animation) so the caller can synchronize `tao`'s cached
/// `WindowFlags::VISIBLE` state.
pub(super) fn start_exit(hwnd: HWND) -> bool {
    // SAFETY: read-only visibility query on UI thread.
    if unsafe { !IsWindowVisible(hwnd).as_bool() } {
        return true;
    }

    // If the launcher is still the foreground window (e.g. Esc or Alt+F4),
    // return focus to the previously active window immediately at t = 0 ms so
    // keyboard input reaches the underlying app without waiting for fade-out.
    // SAFETY: foreground query and handoff from the currently active window.
    unsafe {
        if GetForegroundWindow() == hwnd {
            let prev = HWND(PREVIOUS_FOREGROUND.swap(0, Ordering::AcqRel) as *mut _);
            if !prev.0.is_null()
                && prev != hwnd
                && IsWindow(Some(prev)).as_bool()
                && IsWindowVisible(prev).as_bool()
            {
                let _ = SetForegroundWindow(prev);
            }
        }
    }

    let mut rect = RECT::default();
    // SAFETY: read-only window rect query on UI thread.
    let has_rect = unsafe { GetWindowRect(hwnd, &mut rect).is_ok() };
    // SAFETY: read-only DPI query on UI thread.
    let dpi = unsafe { GetDpiForWindow(hwnd) }.max(96);

    let anim = animator();
    let mut guard = anim.state.lock().unwrap_or_else(|e| e.into_inner());
    if guard.phase == Phase::Exiting {
        return false;
    }

    let (anchor_x, rest_y, cur_alpha, cur_y) = match guard.track {
        Some(track) if guard.phase == Phase::Entering => {
            let sample = track.sample(Instant::now());
            (track.anchor_x, track.rest_y, sample.alpha, sample.y)
        }
        _ => {
            let x = if has_rect { rect.left } else { 0 };
            let y = if has_rect { rect.top } else { 0 };
            (x, y, guard.settled_alpha, y)
        }
    };

    if !animations_enabled() || !has_rect || cur_alpha == 0 {
        guard.generation = guard.generation.wrapping_add(1);
        guard.phase = Phase::Idle;
        guard.track = None;
        guard.settled_alpha = 0;
        guard.pacer_hwnd = 0;
        drop(guard);

        CLICK_THROUGH.store(false, Ordering::Release);
        sync_ex_style(hwnd);
        // SAFETY: hides owned launcher HWND on UI thread.
        unsafe {
            let _ = ShowWindow(hwnd, SW_HIDE);
        }
        return true;
    }

    CLICK_THROUGH.store(true, Ordering::Release);
    sync_ex_style(hwnd);

    guard.generation = guard.generation.wrapping_add(1);
    let generation = guard.generation;
    let track = AnimationTrack::new_exit(Instant::now(), anchor_x, rest_y, dpi, (cur_alpha, cur_y));
    guard.phase = Phase::Exiting;
    guard.track = Some(track);
    guard.settled_alpha = cur_alpha;
    guard.pacer_hwnd = hwnd.0 as isize;
    guard.pacer_generation = generation;
    TICK_PENDING.store(false, Ordering::Release);
    drop(guard);

    ensure_pacer_thread();
    anim.wake.notify_one();
    false
}

/// Advances the active entrance or exit animation on the UI thread in response
/// to a coalesced `WM_APP_ANIM_STEP` message.
/// Returns `true` when an exit animation just finished hiding the window.
pub(super) fn handle_tick(hwnd: HWND, generation: usize) -> bool {
    TICK_PENDING.store(false, Ordering::Release);

    let step = {
        let mut guard = animator().state.lock().unwrap_or_else(|e| e.into_inner());
        if guard.generation != generation {
            return false;
        }
        let Some(mut track) = guard.track else {
            guard.pacer_hwnd = 0;
            return false;
        };

        let sample = track.sample(Instant::now());
        let alpha_changed = sample.alpha != track.last_alpha;
        let y_changed = sample.y != track.last_y;
        track.last_alpha = sample.alpha;
        track.last_y = sample.y;
        guard.settled_alpha = sample.alpha;

        if sample.done {
            let finished_phase = track.phase;
            let anchor_x = track.anchor_x;
            let rest_y = track.rest_y;
            guard.phase = Phase::Idle;
            guard.track = None;
            guard.pacer_hwnd = 0;
            (
                sample,
                alpha_changed,
                y_changed,
                anchor_x,
                rest_y,
                Some(finished_phase),
            )
        } else {
            let anchor_x = track.anchor_x;
            let rest_y = track.rest_y;
            guard.track = Some(track);
            (sample, alpha_changed, y_changed, anchor_x, rest_y, None)
        }
    };

    let (sample, alpha_changed, y_changed, anchor_x, rest_y, finished_phase) = step;

    if alpha_changed || finished_phase.is_some() {
        // SAFETY: updates layered alpha on owned launcher HWND on UI thread.
        unsafe {
            let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), sample.alpha, LWA_ALPHA);
        }
    }

    if y_changed || finished_phase == Some(Phase::Entering) {
        let target_y = if finished_phase == Some(Phase::Entering) {
            rest_y
        } else {
            sample.y
        };
        // SAFETY: glides owned launcher HWND vertically without resizing or activating.
        unsafe {
            let _ = SetWindowPos(
                hwnd,
                None,
                anchor_x,
                target_y,
                0,
                0,
                SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
            );
        }
    }

    if finished_phase == Some(Phase::Exiting) {
        // SAFETY: hides completed exit window, restores rest position, and clears click-through.
        unsafe {
            let _ = ShowWindow(hwnd, SW_HIDE);
            let _ = SetWindowPos(
                hwnd,
                None,
                anchor_x,
                rest_y,
                0,
                0,
                SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
            );
        }
        CLICK_THROUGH.store(false, Ordering::Release);
        sync_ex_style(hwnd);
        return true;
    }
    false
}

/// Cancels any active animation and stops the background vsync pacer thread.
pub(super) fn shutdown() {
    let Some(anim) = ANIMATOR.get() else {
        return;
    };
    {
        let mut guard = anim.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.generation = guard.generation.wrapping_add(1);
        guard.phase = Phase::Idle;
        guard.track = None;
        guard.pacer_hwnd = 0;
        guard.shutdown = true;
    }
    anim.wake.notify_all();
}

fn sync_ex_style(hwnd: HWND) {
    // SAFETY: updates extended style bits on owned launcher HWND on UI thread.
    unsafe {
        let cur = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
        let desired = apply_animation_ex_style(cur);
        if cur != desired {
            SetWindowLongPtrW(hwnd, GWL_EXSTYLE, desired);
            let _ = SetWindowPos(
                hwnd,
                None,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn easing_curves_and_dpi_scaling_are_bounded_and_monotonic() {
        assert_eq!(ease_out_cubic(0.0), 0.0);
        assert_eq!(ease_out_cubic(1.0), 1.0);
        assert_eq!(ease_out_quart(0.0), 0.0);
        assert_eq!(ease_out_quart(1.0), 1.0);
        assert!(ease_out_quart(0.5) > ease_out_cubic(0.5));
        assert!(ease_out_cubic(0.5) > 0.5);

        assert_eq!(scale_dip(10, 96), 10);
        assert_eq!(scale_dip(10, 144), 15);
        assert_eq!(scale_dip(10, 192), 20);
        assert_eq!(scale_dip(6, 192), 12);
    }

    #[test]
    fn enter_and_exit_tracks_handle_full_and_interrupted_transitions() {
        let t0 = Instant::now();

        // Standard enter from hidden at 200% DPI: starts at alpha=0, y=rest+20.
        let enter = AnimationTrack::new_enter(t0, 640, 404, 192, None);
        assert_eq!(
            enter.sample(t0),
            FrameSample {
                alpha: 0,
                y: 424,
                done: false
            }
        );
        let mid_enter = enter.sample(t0 + Duration::from_millis(75));
        assert!(mid_enter.alpha > 180 && mid_enter.alpha < 255);
        assert!(mid_enter.y >= 404 && mid_enter.y < 410);
        assert!(!mid_enter.done);
        assert_eq!(
            enter.sample(t0 + ENTER_DURATION),
            FrameSample {
                alpha: 255,
                y: 404,
                done: true
            }
        );

        // Interrupt mid-enter into exit: resumes from current (alpha, y), never snaps to 255.
        let exit = AnimationTrack::new_exit(
            t0 + Duration::from_millis(75),
            640,
            404,
            192,
            (mid_enter.alpha, mid_enter.y),
        );
        assert_eq!(exit.start_alpha, mid_enter.alpha);
        assert_eq!(exit.start_y, mid_enter.y);
        assert_eq!(
            exit.sample(t0 + Duration::from_millis(75) + exit.duration),
            FrameSample {
                alpha: 0,
                y: 416,
                done: true
            }
        );

        // Interrupt mid-exit into re-enter: resumes from current (alpha, y), never resets to 0.
        let mid_exit = exit.sample(t0 + Duration::from_millis(105));
        assert!(mid_exit.alpha > 0 && mid_exit.alpha < mid_enter.alpha);
        let reenter = AnimationTrack::new_enter(
            t0 + Duration::from_millis(105),
            640,
            404,
            192,
            Some((mid_exit.alpha, mid_exit.y)),
        );
        assert_eq!(reenter.start_alpha, mid_exit.alpha);
        assert_eq!(reenter.start_y, mid_exit.y);
        assert_eq!(
            reenter.sample(t0 + Duration::from_millis(105) + reenter.duration),
            FrameSample {
                alpha: 255,
                y: 404,
                done: true
            }
        );
    }
}
