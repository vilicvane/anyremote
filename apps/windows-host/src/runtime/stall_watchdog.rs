//! Lock-free main-thread stall watchdog for the Windows host `Runtime` actor.
//!
//! Records the actor's active phase via relaxed/release atomics (~15 ns per
//! transition, zero locks/allocations on the hot path) and logs immediately if
//! any synchronous OS/COM/RPC/driver call stalls the main actor thread.

use std::{
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicU32, AtomicU64, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

const IDLE_SENTINEL: u64 = u64::MAX;
const POLL_INTERVAL: Duration = Duration::from_millis(500);
const STALL_ALERT_MS: u64 = 1_000;
const STALL_REPEAT_MS: u64 = 2_000;
const SLOW_STAGE_LOG_MS: u64 = 500;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub(super) enum Stage {
    IdleWait = 0,
    ObserveAuthority = 1,
    ObserveInputDesktop = 2,
    PollBroker = 3,
    MessageControl = 4,
    MessageInputObserve = 5,
    MessageInputKeyboard = 6,
    MessageInputBeginClick = 7,
    MessageInputPointerMove = 8,
    MessageInputButton = 9,
    MessageInputWheel = 10,
    MessageInputRelease = 11,
    MessageInputHover = 12,
    MessageInputText = 13,
    MessageInputOther = 14,
    MessageDisconnect = 15,
    MessageOther = 16,
    DispatchMessage = 17,
    MainObserve = 18,
    MainObserveApps = 19,
    MainObserveDisplays = 20,
    MainHeldMoves = 21,
    MainPollText = 22,
    MainLayoutAndCleanup = 23,
    MainAudio = 24,
    MainTrayAndCursor = 25,
    MainViewport = 26,
    MainVideo = 27,
    MainDisconnectFailed = 28,
}

impl Stage {
    fn from_u32(raw: u32) -> Self {
        match raw {
            0 => Self::IdleWait,
            1 => Self::ObserveAuthority,
            2 => Self::ObserveInputDesktop,
            3 => Self::PollBroker,
            4 => Self::MessageControl,
            5 => Self::MessageInputObserve,
            6 => Self::MessageInputKeyboard,
            7 => Self::MessageInputBeginClick,
            8 => Self::MessageInputPointerMove,
            9 => Self::MessageInputButton,
            10 => Self::MessageInputWheel,
            11 => Self::MessageInputRelease,
            12 => Self::MessageInputHover,
            13 => Self::MessageInputText,
            14 => Self::MessageInputOther,
            15 => Self::MessageDisconnect,
            16 => Self::MessageOther,
            17 => Self::DispatchMessage,
            18 => Self::MainObserve,
            19 => Self::MainObserveApps,
            20 => Self::MainObserveDisplays,
            21 => Self::MainHeldMoves,
            22 => Self::MainPollText,
            23 => Self::MainLayoutAndCleanup,
            24 => Self::MainAudio,
            25 => Self::MainTrayAndCursor,
            26 => Self::MainViewport,
            27 => Self::MainVideo,
            28 => Self::MainDisconnectFailed,
            _ => Self::MessageOther,
        }
    }

    pub(super) fn name(self) -> &'static str {
        match self {
            Self::IdleWait => "idle_wait",
            Self::ObserveAuthority => "observe_authority",
            Self::ObserveInputDesktop => "observe_input_desktop",
            Self::PollBroker => "poll_broker",
            Self::MessageControl => "msg_control",
            Self::MessageInputObserve => "input_observe",
            Self::MessageInputKeyboard => "input_keyboard",
            Self::MessageInputBeginClick => "input_begin_click",
            Self::MessageInputPointerMove => "input_pointer_move",
            Self::MessageInputButton => "input_button",
            Self::MessageInputWheel => "input_wheel",
            Self::MessageInputRelease => "input_release",
            Self::MessageInputHover => "input_hover",
            Self::MessageInputText => "input_text",
            Self::MessageInputOther => "input_other",
            Self::MessageDisconnect => "msg_disconnect",
            Self::MessageOther => "msg_other",
            Self::DispatchMessage => "dispatch_message",
            Self::MainObserve => "main_observe",
            Self::MainObserveApps => "main_observe_apps",
            Self::MainObserveDisplays => "main_observe_displays",
            Self::MainHeldMoves => "main_held_moves",
            Self::MainPollText => "main_poll_text",
            Self::MainLayoutAndCleanup => "main_layout_cleanup",
            Self::MainAudio => "main_audio",
            Self::MainTrayAndCursor => "main_tray_cursor",
            Self::MainViewport => "main_viewport",
            Self::MainVideo => "main_video",
            Self::MainDisconnectFailed => "main_disconnect_failed",
        }
    }
}

struct Shared {
    started: Instant,
    stage: AtomicU32,
    entered_ms: AtomicU64,
    detail: AtomicU64,
    stop: Mutex<bool>,
    cv: Condvar,
}

impl Shared {
    fn now_ms(&self) -> u64 {
        self.started.elapsed().as_millis() as u64
    }
}

pub(super) struct Watchdog {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

impl Watchdog {
    pub(super) fn start() -> Self {
        let shared = Arc::new(Shared {
            started: Instant::now(),
            stage: AtomicU32::new(Stage::IdleWait as u32),
            entered_ms: AtomicU64::new(IDLE_SENTINEL),
            detail: AtomicU64::new(0),
            stop: Mutex::new(false),
            cv: Condvar::new(),
        });
        let worker_shared = Arc::clone(&shared);
        let thread = thread::Builder::new()
            .name("runtime-watchdog".into())
            .spawn(move || monitor(worker_shared))
            .ok();
        Self { shared, thread }
    }

    /// Record entry into a new runtime stage. Logs if the previous non-idle
    /// stage exceeded `SLOW_STAGE_LOG_MS`.
    pub(super) fn enter(&self, stage: Stage, detail: u64) {
        let now = self.shared.now_ms();
        let prev_entered = self.shared.entered_ms.load(Ordering::Relaxed);
        if prev_entered != IDLE_SENTINEL {
            let elapsed = now.saturating_sub(prev_entered);
            if elapsed >= SLOW_STAGE_LOG_MS {
                let prev_stage = Stage::from_u32(self.shared.stage.load(Ordering::Relaxed));
                let prev_detail = self.shared.detail.load(Ordering::Relaxed);
                crate::diagnostic!(
                    "runtime_slow_stage stage={} elapsed={}ms detail={prev_detail}",
                    prev_stage.name(),
                    elapsed,
                );
            }
        }
        self.shared.stage.store(stage as u32, Ordering::Relaxed);
        self.shared.detail.store(detail, Ordering::Relaxed);
        let stamp = if stage == Stage::IdleWait {
            IDLE_SENTINEL
        } else {
            now
        };
        self.shared.entered_ms.store(stamp, Ordering::Release);
    }
}

impl Drop for Watchdog {
    fn drop(&mut self) {
        self.shared
            .entered_ms
            .store(IDLE_SENTINEL, Ordering::Release);
        {
            let mut stop = self.shared.stop.lock().unwrap_or_else(|e| e.into_inner());
            *stop = true;
        }
        self.shared.cv.notify_all();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn monitor(shared: Arc<Shared>) {
    let mut last_alert: Option<(u64, u64)> = None;
    let mut stop = shared.stop.lock().unwrap_or_else(|e| e.into_inner());
    while !*stop {
        let (guard, _) = shared
            .cv
            .wait_timeout(stop, POLL_INTERVAL)
            .unwrap_or_else(|e| e.into_inner());
        stop = guard;
        if *stop {
            break;
        }
        let entered = shared.entered_ms.load(Ordering::Acquire);
        if entered == IDLE_SENTINEL {
            last_alert = None;
            continue;
        }
        let now = shared.now_ms();
        let elapsed = now.saturating_sub(entered);
        if elapsed < STALL_ALERT_MS {
            continue;
        }
        let should_log = match last_alert {
            Some((prev_entered, prev_at)) if prev_entered == entered => {
                now.saturating_sub(prev_at) >= STALL_REPEAT_MS
            }
            _ => true,
        };
        if should_log {
            let stage = Stage::from_u32(shared.stage.load(Ordering::Relaxed));
            let detail = shared.detail.load(Ordering::Relaxed);
            crate::diagnostic!(
                "runtime_stall_watchdog stage={} elapsed={}ms detail={detail}",
                stage.name(),
                elapsed,
            );
            last_alert = Some((entered, now));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn watchdog_tracks_stages_and_shuts_down_promptly() {
        let started = Instant::now();
        let dog = Watchdog::start();
        dog.enter(Stage::MainObserve, 42);
        assert_eq!(
            Stage::from_u32(dog.shared.stage.load(Ordering::Relaxed)),
            Stage::MainObserve
        );
        assert_eq!(dog.shared.detail.load(Ordering::Relaxed), 42);
        assert_ne!(dog.shared.entered_ms.load(Ordering::Relaxed), IDLE_SENTINEL);
        dog.enter(Stage::IdleWait, 0);
        assert_eq!(dog.shared.entered_ms.load(Ordering::Relaxed), IDLE_SENTINEL);
        drop(dog);
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "watchdog shutdown must not wait for poll interval"
        );
    }
}
