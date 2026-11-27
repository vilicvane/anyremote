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
#[cfg(test)]
mod tests;

#[derive(Clone, Copy)]
struct Query {
    connection: u64,
    request: RequestId,
    attachment: u64,
    mapping: u64,
    window: u64,
    point: [i32; 2],
}

struct Work {
    target: TrackedWindow,
    screen: [i32; 2],
}

pub(super) struct Worker {
    sender: Option<channel::SyncSender<Work>>,
    results: channel::Receiver<Result<(WindowHit, bool)>>,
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
        let (snapshot, local) = view.stream.pointer(query.mapping, query.point)?;
        ensure!(
            snapshot.id == view.target.id(),
            "an owned surface covers the root"
        );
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

    pub(super) fn begin_hit_test(
        &mut self,
        connection: u64,
        request: RequestId,
        attachment: u64,
        mapping: u64,
        window: u64,
        point: [i32; 2],
    ) -> Result<()> {
        ensure!(
            self.hit_tests.pending.is_none(),
            "another hit test is pending"
        );
        let query = Query {
            connection,
            request,
            attachment,
            mapping,
            window,
            point,
        };
        self.publish_released_translation(connection);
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
        let event = match result.and_then(|hit| self.hit_target(query).map(|work| (hit, work))) {
            Ok(((hit, observe_root), work)) => {
                if observe_root
                    && let Ok(before) = work.target.snapshot()
                    && before.foreground
                    && !before.maximized
                {
                    self.hit_tests.drag.offered = Some((query, before, work.screen));
                }
                ServerEvent::WindowHitTest {
                    supports_root_drag: self.hit_tests.drag.offered.is_some(),
                    request_id: query.request,
                    attachment: query.attachment,
                    mapping_id: query.mapping,
                    window_id: query.window,
                    point: query.point,
                    hit,
                }
            }
            Err(error) => ServerEvent::Error {
                request_id: query.request,
                attachment: Some(query.attachment),
                error: Self::failure(control_error_code(&error), error),
            },
        };
        self.control_event(query.connection, event);
    }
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

fn native_hit(work: &Work) -> Result<(WindowHit, bool)> {
    let _dpi = native::PhysicalPixels::new()?;
    let [x, y] = work.screen;
    let (Ok(packed_x), Ok(packed_y)) = (i16::try_from(x), i16::try_from(y)) else {
        return Ok((WindowHit::Other, false));
    };
    let packed = u32::from(packed_x as u16) | (u32::from(packed_y as u16) << 16);
    let root = work.target.hwnd();
    work.target.validate()?;
    let screen = POINT { x, y };
    let actual = window_at_pixel(root, screen);
    if actual != root {
        // A child can handle a tab drag itself or give the press to its root.
        // Preserve its real input and only offer observation on the root's own
        // GUI thread. No explicit hit-test message is sent to a borrowed child.
        // SAFETY: these are value-only relationship and thread identity queries.
        let observe = unsafe {
            if !IsChild(root, actual).as_bool() {
                return Ok((WindowHit::Other, false));
            }
            let thread = GetWindowThreadProcessId(root, None);
            thread != 0 && GetWindowThreadProcessId(actual, None) == thread
        };
        work.target.validate()?;
        if window_at_pixel(root, screen) != actual {
            return Ok((WindowHit::Other, false));
        }
        return Ok((WindowHit::Client, observe));
    }
    let mut hit = 0usize;
    // SAFETY: the query carries only packed value coordinates.
    // The OS writes the synchronous result into local storage. The deadline
    // limits time waiting for an unresponsive source GUI.
    let sent = unsafe {
        SendMessageTimeoutW(
            root,
            WM_NCHITTEST,
            WPARAM(0),
            LPARAM(packed as i32 as isize),
            SMTO_ABORTIFHUNG | SMTO_BLOCK | SMTO_ERRORONEXIT,
            100,
            Some(&mut hit),
        )
    };
    work.target.validate()?;
    if sent.0 == 0 || window_at_pixel(root, screen) != root {
        return Ok((WindowHit::Other, false));
    }
    Ok((
        match hit as u32 {
            HTCLIENT => WindowHit::Client,
            HTCAPTION => WindowHit::Caption,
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
        hit as u32 == HTCLIENT,
    ))
}
