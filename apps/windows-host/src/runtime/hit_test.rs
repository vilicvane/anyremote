//! A window procedure can stall. Keep its bounded, read-only hit query off
//! the session actor so focus loss, disconnect and input release stay live.
use super::*;
use anyremote_session::WindowHit;
use std::{sync::mpsc as channel, thread};
use windows::Win32::{
    Foundation::{GetLastError, LPARAM, POINT, SetLastError, WIN32_ERROR, WPARAM},
    Graphics::Gdi::MapWindowPoints,
};
#[path = "source_drag.rs"]
mod source_drag;
pub(super) use source_drag::{
    awaiting_drop_target, drag_modifiers, live_snapshot_retry, owned_key_ups,
    thread_drag_owner_retry,
};
#[cfg(test)]
mod tests;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Query {
    pub(super) connection: u64,
    pub(super) request: RequestId,
    pub(super) attachment: u64,
    pub(super) mapping: u64,
    pub(super) window: u64,
    pub(super) point: [i32; 2],
    pub(super) layout_generation: Option<u64>,
    pub(super) presented_landings: bool,
    pub(super) scene: u64,
}

struct Work {
    target: TrackedWindow,
    screen: [i32; 2],
}

struct NativeHit {
    hit: WindowHit,
    observe_root: bool,
    caption_child: Option<usize>,
    caption_menu: bool,
}

impl NativeHit {
    fn new(hit: WindowHit, observe_root: bool) -> Self {
        Self {
            caption_menu: hit == WindowHit::Caption,
            hit,
            observe_root,
            caption_child: None,
        }
    }
}

struct Offer {
    workspace: Option<anyremote_windows_control::DragWorkspace>,
    layout_generation: Option<u64>,
    query: Query,
    original: anyremote_windows_control::WindowSnapshot,
    anchor: [i32; 2],
    caption_child: Option<usize>,
}

pub(super) struct Worker {
    sender: Option<channel::SyncSender<Work>>,
    results: channel::Receiver<Result<NativeHit>>,
    thread: Option<thread::JoinHandle<()>>,
    pending: Option<Query>,
    drag: source_drag::State,
}

impl Worker {
    pub(super) fn new(thread_id: u32) -> Result<Self> {
        let (sender, work) = channel::sync_channel::<Work>(1);
        let (completed, results) = channel::sync_channel(1);
        let thread = thread::Builder::new()
            .name("window-hit-test".into())
            .spawn(move || {
                while let Ok(job) = work.recv() {
                    let result = native_hit(&job);
                    if completed.send(result).is_err() {
                        break;
                    }
                    native::wake_thread(thread_id, WAKE);
                }
            })?;
        Ok(Self {
            sender: Some(sender),
            results,
            thread: Some(thread),
            pending: None,
            drag: Default::default(),
        })
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.sender.take();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Worker {
    pub(super) fn invalidate_drag(&mut self) {
        self.drag.invalidate();
    }

    pub(super) fn poll_shield(&mut self) {
        self.drag.shield.poll_retire();
    }

    pub(super) fn shield_deadline(&self) -> Option<Instant> {
        self.drag.shield.retire_deadline()
    }
}

impl Runtime {
    fn hit_target(&self, query: Query) -> Result<Work> {
        ensure!(!self.viewport.busy(), "window viewport is changing");
        ensure!(
            self.authority.allowed(),
            "Windows session authority was revoked"
        );
        let lease = self.state.attachment(query.connection, query.attachment)?;
        ensure!(
            lease.target.window_id() == Some(query.window),
            "hit test requires the attached root"
        );
        let active = self.active.as_ref().context("attachment retired")?;
        ensure!(active.identity.id == query.attachment, "attachment changed");
        let view = active.view.window()?;
        let (snapshot, local) = view.stream.hit_point(query.mapping, query.point)?;
        let x = snapshot
            .client
            .left
            .checked_add(local.x)
            .context("invalid screen x")?;
        let y = snapshot
            .client
            .top
            .checked_add(local.y)
            .context("invalid screen y")?;
        Ok(Work {
            target: view.target.clone(),
            screen: [x, y],
        })
    }

    pub(super) fn begin_hit_test(&mut self, query: Query) -> Result<()> {
        self.hit_tests.drag.shield.hide();
        ensure!(
            self.hit_tests.pending.is_none(),
            "another hit test is pending"
        );
        let query = Query {
            scene: self.input_scene_generation,
            ..query
        };
        self.publish_released_translation(query.connection);
        let work = self.hit_target(query)?;
        self.hit_tests
            .sender
            .as_ref()
            .context("window query worker stopped")?
            .try_send(work)
            .map_err(|_| anyhow::anyhow!("window query worker unavailable"))?;
        self.hit_tests.pending = Some(query);
        Ok(())
    }

    pub(super) fn complete_hit_test(&mut self) {
        let Some(query) = self.hit_tests.pending else {
            return;
        };
        let result = match self.hit_tests.results.try_recv() {
            Ok(result) => result,
            Err(channel::TryRecvError::Empty) => return,
            Err(channel::TryRecvError::Disconnected) => {
                Err(anyhow::anyhow!("window query worker stopped"))
            }
        };
        self.hit_tests.pending = None;
        if !self.clients.contains_key(&query.connection) {
            return;
        }
        // The owner, family/occlusion or mapping may have changed while the
        // other GUI thread was answering. Validate the original binding again.
        self.hit_tests.drag.offered = None;
        let event =
            match result
                .and_then(|hit| self.hit_target(query).map(|work| (hit, work)))
                .and_then(|resolved| {
                    ensure!(
                        query.scene == self.input_scene_generation,
                        "input scene changed during hit test"
                    );
                    Ok(resolved)
                }) {
                Ok((hit, work)) => {
                    if hit.observe_root
                        && let Ok(before) = work.target.snapshot_settled()
                    {
                        let layout_generation = query.layout_generation.filter(|&generation| {
                            self.landing_generation(query.connection, query.attachment)
                                == Some(generation)
                        });
                        let workspace = ((layout_generation.is_some() || query.presented_landings)
                            && self.ordinary_desktop_ready()
                            && self.display_fault.is_none()
                            && !self.display_targets.is_empty())
                        .then(|| {
                            anyremote_windows_control::DragWorkspace::new(
                                &self.tracker,
                                &self.display_targets,
                            )
                            .ok()
                        })
                        .flatten();
                        if before.foreground || workspace.is_some() {
                            self.hit_tests.drag.offered = Some(Offer {
                                workspace,
                                layout_generation,
                                query: Query {
                                    layout_generation,
                                    ..query
                                },
                                original: before,
                                anchor: work.screen,
                                caption_child: hit.caption_child,
                            });
                        }
                    }
                    ServerEvent::WindowHitTest {
                        supports_root_drag: self.hit_tests.drag.offered.is_some(),
                        supports_ordered_release: self.hit_tests.drag.offered.is_some(),
                        preserves_drag_modifiers: self.hit_tests.drag.offered.is_some(),
                        caption_menu: hit.caption_menu,
                        presented_landings: self.hit_tests.drag.offered.as_ref().is_some_and(
                            |offer| query.presented_landings && offer.workspace.is_some(),
                        ),
                        layout_generation: self
                            .hit_tests
                            .drag
                            .offered
                            .as_ref()
                            .and_then(|offer| offer.layout_generation),
                        supports_source_landing: self.hit_tests.drag.offered.as_ref().is_some_and(
                            |offer| offer.layout_generation.is_some() || offer.workspace.is_some(),
                        ),
                        request_id: query.request,
                        attachment: query.attachment,
                        mapping_id: query.mapping,
                        window_id: query.window,
                        point: query.point,
                        hit: hit.hit,
                    }
                }
                Err(error) => {
                    crate::diagnostic!(
                        "window hit test rejected: attachment={} request={} error={}",
                        query.attachment,
                        query.request.get(),
                        error
                    );
                    ServerEvent::Error {
                        request_id: query.request,
                        attachment: Some(query.attachment),
                        error: Self::failure(control_error_code(&error), error),
                    }
                }
            };
        self.control_event(query.connection, event);
    }

    /// Recheck the offered caption at the actual DOWN. Losing this observation
    /// only disables local presentation feedback. The APP still gets its press.
    pub(super) fn recheck_caption_press(&mut self, connection: u64, request: &InputRequest) {
        let Some(offer) = &mut self.hit_tests.drag.offered else {
            return;
        };
        let Some(child) = offer.caption_child else {
            return;
        };
        if offer.query.connection != connection
            || offer.query.attachment != request.attachment
            || Some(offer.query.request) != request.observe_root_drag
        {
            return;
        }
        let view = self.active.as_ref().and_then(|a| a.view.window().ok());
        let valid = view.is_some_and(|view| {
            if view.input.owns_button(anyremote_input::Button::Left) {
                return false;
            }
            let Ok(_dpi) = native::PhysicalPixels::new() else {
                return false;
            };
            let [x, y] = offer.anchor;
            view.target.snapshot_settled().is_ok_and(|now| {
                caption_press_matches(
                    &offer.original,
                    &now,
                    offer.workspace.is_some()
                        && matches!(request.command, InputCommand::BeginClick { .. }),
                ) && caption_receiver(view.target.hwnd(), POINT { x, y }, HWND(child as *mut _))
            })
        });
        if !valid {
            offer.caption_child = None;
        }
    }
}

// BeginClick checks foreground after the native press. A still-background
// caption at the pre-write check must retain its exact child observation.
fn caption_press_matches(
    original: &WindowSnapshot,
    now: &WindowSnapshot,
    activating: bool,
) -> bool {
    crate::window_stream::same_landing(original, now)
        && if activating && !original.foreground {
            now.foreground || now.input_revision == original.input_revision
        } else {
            now.foreground && now.input_revision == original.input_revision
        }
}

/// A geometric child under a composition root can belong to a tab or another
/// control. Only query a child that Windows itself returned at this pixel.
fn caption_receiver(root: HWND, screen: POINT, child: HWND) -> bool {
    // SAFETY: these calls read the current routing, relationship and GUI thread.
    unsafe {
        let thread = GetWindowThreadProcessId(root, None);
        thread != 0
            && child != root
            && WindowFromPoint(screen) == child
            && IsChild(root, child).as_bool()
            && GetWindowThreadProcessId(child, None) == thread
    }
}

fn native_hit_code(hwnd: HWND, packed: u32, timeout_ms: u32) -> Option<u32> {
    let mut hit = 0usize;
    // SAFETY: WM_NCHITTEST carries only the packed screen coordinate. The OS
    // writes the result in local storage and bounds the cross-thread wait.
    let sent = unsafe {
        SendMessageTimeoutW(
            hwnd,
            WM_NCHITTEST,
            WPARAM(0),
            LPARAM(packed as i32 as isize),
            SMTO_ABORTIFHUNG | SMTO_BLOCK | SMTO_ERRORONEXIT,
            timeout_ms,
            Some(&mut hit),
        )
    };
    (sent.0 != 0).then_some(hit as u32)
}

/// WindowFromPoint can return a composition host even where Windows delivers a
/// real press to content in its visible child. A root-only nonclient answer at
/// such a pixel must not turn a tab or a button into a local frame gesture.
fn window_at_pixel(root: HWND, screen: POINT) -> HWND {
    // SAFETY: these User32 queries read existing window relationships and map
    // one physical coordinate. They never send messages to a covering HWND.
    unsafe {
        let actual = WindowFromPoint(screen);
        if actual != root {
            return actual;
        }
        let mut local = [screen];
        SetLastError(WIN32_ERROR(0));
        if MapWindowPoints(None, Some(root), &mut local) == 0 && GetLastError().0 != 0 {
            return HWND::default();
        }
        ChildWindowFromPointEx(root, local[0], CWP_SKIPINVISIBLE | CWP_SKIPDISABLED)
    }
}

fn native_hit(work: &Work) -> Result<NativeHit> {
    let _dpi = native::PhysicalPixels::new()?;
    let [x, y] = work.screen;
    let (Ok(packed_x), Ok(packed_y)) = (i16::try_from(x), i16::try_from(y)) else {
        return Ok(NativeHit::new(WindowHit::Other, false));
    };
    let packed = u32::from(packed_x as u16) | (u32::from(packed_y as u16) << 16);
    let root = work.target.hwnd();
    work.target.validate()?;
    let screen = POINT { x, y };
    let actual = window_at_pixel(root, screen);
    if actual != root {
        // A child can handle a tab drag itself or give the press to its root.
        // Preserve its real input and only offer observation on the root's own
        // GUI thread. Its optional caption answer describes the press origin.
        // SAFETY: these are value-only relationship and thread identity queries.
        let observe = unsafe {
            if !IsChild(root, actual).as_bool() {
                return Ok(NativeHit::new(WindowHit::Other, false));
            }
            let thread = GetWindowThreadProcessId(root, None);
            thread != 0 && GetWindowThreadProcessId(actual, None) == thread
        };
        let actual_hit = native_hit_code(actual, packed, 20);
        let child_is_caption = actual_hit == Some(HTCAPTION)
            || (actual_hit == Some(HTTRANSPARENT as u32)
                && native_hit_code(root, packed, 20) == Some(HTCAPTION));
        let caption_child = (observe
            && caption_receiver(root, screen, actual)
            && child_is_caption
            && caption_receiver(root, screen, actual))
        .then_some(actual.0 as usize);
        let caption_menu = caption_child.is_some()
            || matches!(actual_hit, Some(HTCAPTION | HTSYSMENU))
            || (actual_hit == Some(HTTRANSPARENT as u32)
                && matches!(
                    native_hit_code(root, packed, 20),
                    Some(HTCAPTION | HTSYSMENU)
                ));
        work.target.validate()?;
        if window_at_pixel(root, screen) != actual {
            return Ok(NativeHit::new(WindowHit::Other, false));
        }
        return Ok(NativeHit {
            hit: WindowHit::Client,
            observe_root: observe,
            caption_child,
            caption_menu,
        });
    }
    let hit = native_hit_code(root, packed, 100);
    work.target.validate()?;
    let Some(hit) = hit.filter(|_| window_at_pixel(root, screen) == root) else {
        return Ok(NativeHit::new(WindowHit::Other, false));
    };
    Ok(NativeHit::new(
        match hit {
            HTCLIENT => WindowHit::Client,
            HTCAPTION | HTSYSMENU => WindowHit::Caption,
            HTLEFT => WindowHit::Left,
            HTRIGHT => WindowHit::Right,
            HTTOP => WindowHit::Top,
            HTBOTTOM => WindowHit::Bottom,
            HTTOPLEFT => WindowHit::TopLeft,
            HTTOPRIGHT => WindowHit::TopRight,
            HTBOTTOMLEFT => WindowHit::BottomLeft,
            HTBOTTOMRIGHT => WindowHit::BottomRight,
            _ => WindowHit::Other,
        },
        hit == HTCLIENT,
    ))
}
