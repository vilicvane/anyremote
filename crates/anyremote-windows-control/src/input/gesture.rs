//! Private desktop capture routing and one cancellation request per UI thread.
use super::{
    cancel_mode::ModeRequest,
    capture::{CaptureLease, PointerOrigin},
    *,
};
use windows::Win32::Foundation::{LPARAM, WPARAM};

#[derive(Default)]
pub(super) struct DesktopGesture {
    captures: Vec<CaptureLease>,
    cancellation: Vec<Cancellation>,
    origins: usize,
}

struct Cancellation {
    origin: PointerOrigin,
    destination: Option<CaptureLease>,
    precaution_attempted: bool,
    precaution: Option<ModeRequest>,
    mode: Option<ModeRequest>,
    escape_down: bool,
    escape_up: bool,
}

impl DesktopGesture {
    pub(super) fn identities(&self) -> usize {
        self.captures.len() + self.origins
    }

    pub(super) fn origin(
        &mut self,
        root: TrackedWindow,
        hit: HWND,
        windows: usize,
    ) -> Result<PointerOrigin, Error> {
        self.reserve_identity(windows)?;
        let origin = PointerOrigin::from_hit(root, hit)?;
        // Origin markers may remain through their capture leases even after an
        // individual button ends. Keep their budget until the whole gesture ends.
        self.origins += 1;
        Ok(origin)
    }

    pub(super) fn reserve_identity(&self, windows: usize) -> Result<(), Error> {
        // At most one original thread per owned physical button can need a
        // cleanup-only capture. Keep those slots out of the routing budget.
        if self.identities() + windows >= 64 - Button::ALL.len() {
            return Err(Error::InvalidTarget(
                "desktop gesture exceeded 64 capture identities",
            ));
        }
        Ok(())
    }

    pub(super) fn capture(
        &mut self,
        origin: &PointerOrigin,
        hwnd: HWND,
        windows: usize,
    ) -> Result<CaptureLease, Error> {
        for capture in &self.captures {
            if capture.hwnd() == hwnd && capture.validate_current()? {
                return Ok(capture.clone());
            }
        }
        self.reserve_identity(windows)?;
        let capture = origin.bind_capture(hwnd)?;
        self.captures.push(capture.clone());
        Ok(capture)
    }

    pub(super) fn cancel(&mut self, origins: &[PointerOrigin]) -> Result<(), Error> {
        if origins.is_empty() {
            return Err(Error::StaleTarget);
        }
        let mut first_error = None;
        for origin in origins {
            let index = match self
                .cancellation
                .iter()
                .position(|request| request.origin.same_thread(origin))
            {
                Some(index) => index,
                None => {
                    self.cancellation.push(Cancellation {
                        origin: origin.clone(),
                        destination: None,
                        precaution_attempted: false,
                        precaution: None,
                        mode: None,
                        escape_down: false,
                        escape_up: false,
                    });
                    self.cancellation.len() - 1
                }
            };
            let result = (|| {
                if self.cancellation[index].destination.is_none() {
                    if origin.capture()?.is_none() {
                        self.cancellation[index].precaution()?;
                    }
                    if let Some(hwnd) = origin.capture()? {
                        // Cleanup has one reserved slot per owned button and
                        // binds only once per exact origin thread. Exhausting
                        // routing identities must never prevent cancellation.
                        let capture = origin.bind_capture(hwnd)?;
                        self.cancellation[index].destination = Some(capture);
                    }
                }
                self.cancellation[index].request()
            })();
            if let Err(error) = result {
                first_error.get_or_insert(error);
            }
        }
        // Sending cancellation is only queue admission. Observe every retained
        // thread, even when another one's queue or identity check failed.
        for origin in origins {
            match origin.capture() {
                Ok(None) => {}
                Ok(Some(_)) => {
                    first_error.get_or_insert(Error::CleanupPending);
                }
                Err(error) => {
                    first_error.get_or_insert(error);
                }
            }
        }
        first_error.map_or(Ok(()), Err)
    }
}

impl Cancellation {
    fn precaution(&mut self) -> Result<(), Error> {
        if self.precaution_attempted {
            return Ok(());
        }
        // A stale original HWND forbids a source message. Record that outcome
        // once; the independent retained-thread capture remains authoritative.
        let hit = match self.origin.cleanup_hit() {
            Err(Error::StaleTarget) => {
                self.precaution_attempted = true;
                return Err(Error::StaleTarget);
            }
            result => result?,
        };
        if let Some(hit) = hit {
            self.precaution = Some(ModeRequest::send(&self.origin, hit)?);
        }
        self.precaution_attempted = true;
        Ok(())
    }

    fn await_messages(&self) -> Result<(), Error> {
        if self
            .precaution
            .as_ref()
            .is_some_and(|request| !request.completed())
            && self.origin.cleanup_hit()?.is_some()
        {
            return Err(Error::CleanupPending);
        }
        if self
            .mode
            .as_ref()
            .is_some_and(|request| !request.completed())
            && self
                .destination
                .as_ref()
                .expect("mode has a capture")
                .exists()?
        {
            return Err(Error::CleanupPending);
        }
        Ok(())
    }

    fn request(&mut self) -> Result<(), Error> {
        // A stale cookie forbids more messages, but cannot keep cleanup pending
        // after the retained original thread independently reports no capture.
        if self.origin.capture()?.is_none() {
            return self.await_messages();
        }
        let Some(capture) = &self.destination else {
            return Ok(());
        };
        // A capture handoff never grants permission to replay Escape to a new
        // recipient. The original thread remains quarantined until clear.
        if !capture.validate_current()? {
            return self.await_messages();
        }
        if self.mode.is_none() {
            self.mode = Some(ModeRequest::send(&self.origin, capture.hwnd())?);
        }
        // An elapsed timeout never grants permission for semantic Escape.
        // The original mode message must have actually returned first.
        self.await_messages()?;
        // The tested OLE loop ignores WM_CANCELMODE but recognizes a queued
        // Escape. Other sources may ignore both, so capture must still end.
        // Never insert a global keyboard event or claim Escape ownership.
        for (posted, message, flags) in [
            (&mut self.escape_down, WM_KEYDOWN, 0x0001_0001_isize),
            (&mut self.escape_up, WM_KEYUP, 0xc001_0001_u32 as isize),
        ] {
            if !*posted && capture.validate_current()? {
                // SAFETY: Revalidated capture-only identity, value-only key message.
                unsafe { PostMessageW(Some(capture.hwnd()), message, WPARAM(0x1b), LPARAM(flags)) }
                    .map_err(|error| Error::native("post capture cancellation Escape", error))?;
                *posted = true;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
