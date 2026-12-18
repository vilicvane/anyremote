//! Z-order preparation only for an explicit pointer DOWN.
use crate::{Error, TrackedWindow};
use windows::Win32::{
    Foundation::{HWND, POINT},
    UI::WindowsAndMessaging::*,
};

struct Entry {
    target: TrackedWindow,
    topmost: bool,
}

struct Family {
    entries: Vec<Entry>,
    restored: bool,
}

fn topmost(target: &TrackedWindow) -> Result<bool, Error> {
    target.validate()?;
    // SAFETY: The window lifetime was validated; this only reads its style.
    let value = unsafe { GetWindowLongW(target.hwnd(), GWL_EXSTYLE) as u32 };
    target.validate()?;
    Ok(value & WS_EX_TOPMOST.0 != 0)
}

fn position(target: &TrackedWindow, after: HWND) -> Result<(), Error> {
    target.validate()?;
    // SAFETY: Change only the validated window's z-order, without activation,
    // movement or resizing. Every temporary topmost change is restored below.
    unsafe {
        SetWindowPos(
            target.hwnd(),
            Some(after),
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER,
        )
    }
    .map_err(|e| Error::native("raise explicit click target", e))?;
    target.validate()
}

impl Family {
    fn capture(target: &TrackedWindow, pid: u32) -> Result<Self, Error> {
        target.validate()?;
        // SAFETY: Read the validated target's native root owner.
        let root = unsafe { GetAncestor(target.hwnd(), GA_ROOTOWNER) };
        let all_windows = crate::discovery::enumerate_all_bands()?;
        let mut windows = Vec::new();
        let mut overflow = false;
        for hwnd in all_windows {
            // SAFETY: Query only the current native owner relationship.
            if unsafe { GetAncestor(hwnd, GA_ROOTOWNER) } == root {
                if windows.len() == 256 {
                    overflow = true;
                    break;
                }
                windows.push(hwnd);
            }
        }
        if overflow || !windows.contains(&target.hwnd()) {
            return Err(Error::InvalidTarget(
                "owner family changed or exceeds 256 windows",
            ));
        }
        let mut entries = Vec::with_capacity(windows.len());
        for hwnd in windows {
            let member = target.track_related(hwnd)?;
            let snapshot = member.snapshot()?;
            // SAFETY: Identity is strongly tracked; recheck the current owner relationship.
            if snapshot.pid != pid || unsafe { GetAncestor(hwnd, GA_ROOTOWNER) } != root {
                return Err(Error::InvalidTarget(
                    "cross-process or changed owner family",
                ));
            }
            entries.push(Entry {
                topmost: topmost(&member)?,
                target: member,
            });
        }
        Ok(Self {
            entries,
            restored: false,
        })
    }

    fn restore(&mut self) -> Result<(), Error> {
        self.restored = true;
        let mut first = None;
        // Demotion propagates through owners and owned windows. Restore all
        // non-topmost entries first, then topmost entries from back to front.
        for desired in [false, true] {
            for entry in self.entries.iter().rev().filter(|e| e.topmost == desired) {
                let result = (|| {
                    if topmost(&entry.target)? != desired {
                        position(
                            &entry.target,
                            if desired {
                                HWND_TOPMOST
                            } else {
                                HWND_NOTOPMOST
                            },
                        )?;
                    }
                    Ok(())
                })();
                if let Err(error) = result {
                    first.get_or_insert(error);
                }
            }
        }
        for entry in &self.entries {
            let result = topmost(&entry.target).and_then(|value| {
                if value == entry.topmost {
                    Ok(())
                } else {
                    Err(Error::StateChanged)
                }
            });
            if let Err(error) = result {
                first.get_or_insert(error);
            }
        }
        first.map_or(Ok(()), Err)
    }
}

impl Drop for Family {
    fn drop(&mut self) {
        if !self.restored {
            let _ = self.restore();
        }
    }
}

pub(crate) fn raise(target: &TrackedWindow, pid: u32, point: POINT) -> Result<(), Error> {
    // Do not alter z-order if the intended target is already under this click.
    if hit(target, point)? {
        return Ok(());
    }
    let mut family = Family::capture(target, pid)?;
    let result = (|| {
        position(target, HWND_TOP)?;
        if !hit(target, point)? {
            let was_topmost = topmost(target)?;
            position(target, HWND_TOPMOST)?;
            if !was_topmost {
                position(target, HWND_NOTOPMOST)?;
            }
        }
        Ok(())
    })();
    if let Err(restore) = family.restore() {
        return Err(Error::ZOrderRestore {
            operation: result.err().map(Box::new),
            restore: Box::new(restore),
        });
    }
    result?;
    if hit(target, point)? {
        Ok(())
    } else {
        Err(Error::OutsideTarget)
    }
}

fn hit(target: &TrackedWindow, point: POINT) -> Result<bool, Error> {
    target.validate()?;
    // SAFETY: Value-only hit test and native descendant query, without messages.
    let hit = unsafe { WindowFromPoint(point) };
    // SAFETY: IsChild accepts window handles without dereferencing application memory.
    Ok(hit == target.hwnd() || unsafe { IsChild(target.hwnd(), hit).as_bool() })
}
