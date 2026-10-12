//! Experimental, reversible NOACTIVATE lease for one verified Explorer preview.
//! This prevents the measured button-down activation only; it does not claim
//! to fix the separate proxy-to-APP activation observed on button-up.
//!
//! Acquire only after the source has associated this panel with its current
//! preview. Keep it for that panel's visible lifetime, not just SendInput's
//! synchronous call. On an observed DESTROY, call `destroyed` before another
//! panel can reuse the HWND. Otherwise call `close` on hide, cancellation or
//! shutdown and retain the lease if cleanup fails. No timer or retry is owned
//! by this module. All methods and Drop stay on the source's message thread.

use std::{fs::File, io::Write, marker::PhantomData, path::PathBuf, rc::Rc};

use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use windows::{
    Win32::{
        Foundation::*,
        Security::{GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation},
        System::{Com::CoCreateGuid, RemoteDesktop::ProcessIdToSessionId, Threading::*},
        UI::WindowsAndMessaging::*,
    },
    core::{PCWSTR, PWSTR, w},
};

const NOACTIVATE: isize = WS_EX_NOACTIVATE.0 as isize;
// This is our own public SetPropW marker, not a Windows private property. A
// per-lease random value distinguishes reuse even on the same Explorer thread.
const LEASE_PROPERTY: PCWSTR =
    w!("AnyRemote.ShellPreview.NoActivateLease.{53E523D2-45D3-41CD-93AC-140F4C30F188}");

#[derive(Clone, Debug, PartialEq, Eq)]
struct Identity {
    hwnd: usize,
    pid: u32,
    thread: u32,
    session: u32,
    class: String,
}

impl Identity {
    fn read(window: HWND) -> Result<Self> {
        ensure!(
            unsafe { IsWindow(Some(window)) }.as_bool(),
            "panel HWND no longer exists"
        );
        let mut pid = 0;
        let thread = unsafe { GetWindowThreadProcessId(window, Some(&mut pid)) };
        ensure!(pid != 0 && thread != 0, "panel HWND identity unavailable");
        let mut name = [0; 256];
        let count = unsafe { GetClassNameW(window, &mut name) };
        ensure!(count > 0, "panel class unavailable");
        Ok(Self {
            hwnd: window.0 as usize,
            pid,
            thread,
            session: session(pid)?,
            class: String::from_utf16_lossy(&name[..count as usize]),
        })
    }

    fn window(&self) -> HWND {
        HWND(self.hwnd as *mut _)
    }

    fn json(&self) -> Value {
        json!({"hwnd":self.hwnd,"pid":self.pid,"thread":self.thread,
            "session":self.session,"class":self.class})
    }
}

/// Only the bit added by this lease is owned. Other bits are always taken from
/// the style read immediately before restoration, never from an old snapshot.
#[derive(Clone, Copy, Debug)]
struct StylePolicy {
    added: bool,
}

impl StylePolicy {
    fn new(original: isize) -> Self {
        Self {
            added: original & NOACTIVATE == 0,
        }
    }

    fn apply(self, current: isize) -> isize {
        current | NOACTIVATE
    }

    fn restore(self, current: isize) -> isize {
        if self.added {
            current & !NOACTIVATE
        } else {
            current
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum RestoreAction {
    WindowGone,
    IdentityChanged,
    LeaseChanged,
    Unchanged,
    Write(isize),
}

fn restore_action(
    original: &Identity,
    current: Option<&Identity>,
    marker_matches: bool,
    policy: StylePolicy,
    current_style: isize,
) -> RestoreAction {
    let Some(current) = current else {
        return RestoreAction::WindowGone;
    };
    if current != original {
        return RestoreAction::IdentityChanged;
    }
    if !marker_matches {
        return RestoreAction::LeaseChanged;
    }
    let restored = policy.restore(current_style);
    if restored == current_style {
        RestoreAction::Unchanged
    } else {
        RestoreAction::Write(restored)
    }
}

struct Handle(HANDLE);
impl Drop for Handle {
    fn drop(&mut self) {
        let _ = unsafe { CloseHandle(self.0) };
    }
}

fn session(pid: u32) -> Result<u32> {
    let mut value = 0;
    unsafe { ProcessIdToSessionId(pid, &mut value) }?;
    Ok(value)
}

fn ordinary_explorer(pid: u32) -> Result<()> {
    let process = Handle(unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }?);
    let mut path = [0; 32768];
    let mut count = path.len() as u32;
    unsafe {
        QueryFullProcessImageNameW(
            process.0,
            PROCESS_NAME_WIN32,
            PWSTR(path.as_mut_ptr()),
            &mut count,
        )
    }?;
    let actual = PathBuf::from(String::from_utf16_lossy(&path[..count as usize]));
    let expected = PathBuf::from(std::env::var_os("SystemRoot").context("SystemRoot unavailable")?)
        .join("explorer.exe");
    ensure!(
        actual
            .to_string_lossy()
            .eq_ignore_ascii_case(&expected.to_string_lossy()),
        "Shell process is not the Windows Explorer executable"
    );
    let mut token = HANDLE::default();
    unsafe { OpenProcessToken(process.0, TOKEN_QUERY, &mut token) }?;
    let token = Handle(token);
    let mut elevation = TOKEN_ELEVATION::default();
    let mut returned = 0;
    unsafe {
        GetTokenInformation(
            token.0,
            TokenElevation,
            Some((&mut elevation as *mut TOKEN_ELEVATION).cast()),
            size_of::<TOKEN_ELEVATION>() as u32,
            &mut returned,
        )
    }?;
    ensure!(
        elevation.TokenIsElevated == 0,
        "elevated Explorer is outside this experiment"
    );
    Ok(())
}

fn style(window: HWND) -> Result<isize> {
    unsafe {
        SetLastError(WIN32_ERROR(0));
        let value = GetWindowLongPtrW(window, GWL_EXSTYLE);
        let error = GetLastError();
        ensure!(
            value != 0 || error.0 == 0,
            "read panel extended style: {}",
            error.0
        );
        Ok(value)
    }
}

fn set_style(window: HWND, value: isize) -> Result<()> {
    unsafe {
        SetLastError(WIN32_ERROR(0));
        let previous = SetWindowLongPtrW(window, GWL_EXSTYLE, value);
        let error = GetLastError();
        ensure!(
            previous != 0 || error.0 == 0,
            "write panel extended style: {}",
            error.0
        );
    }
    Ok(())
}

pub(crate) struct PanelActivationLease {
    panel: Identity,
    policy: StylePolicy,
    closed: bool,
    cookie: usize,
    marker_owned: bool,
    log: File,
    _message_thread: PhantomData<Rc<()>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PanelLifetime {
    Visible,
    Hidden,
    /// The original window was destroyed or its HWND now names another identity.
    Gone,
}

impl PanelActivationLease {
    pub(crate) fn hwnd(&self) -> HWND {
        self.panel.window()
    }

    /// Capture geometry changes do not end the native panel's lifetime. The
    /// source should retain this lease while Visible, including after UP has
    /// only been queued, and wait for its existing hide/destroy events.
    pub(crate) fn lifetime(&self) -> Result<PanelLifetime> {
        let window = self.panel.window();
        if self.closed || !unsafe { IsWindow(Some(window)) }.as_bool() {
            return Ok(PanelLifetime::Gone);
        }
        if Identity::read(window)? != self.panel || !self.marker_matches() {
            return Ok(PanelLifetime::Gone);
        }
        Ok(if unsafe { IsWindowVisible(window) }.as_bool() {
            PanelLifetime::Visible
        } else {
            PanelLifetime::Hidden
        })
    }

    /// The caller must already have associated this exact panel with its active
    /// preview. Class/PID checks alone do not establish a XAML island's content.
    /// `log` should be a clone of the source's diagnostic file handle.
    pub(crate) fn acquire(window: HWND, expected_explorer_pid: u32, log: File) -> Result<Self> {
        ensure!(
            std::env::var("COMPUTERNAME")?.eq_ignore_ascii_case("ANYREMOTE-LAB"),
            "dedicated VM only"
        );
        let panel = Identity::read(window)?;
        let current_session = session(unsafe { GetCurrentProcessId() })?;
        ensure!(
            current_session != 0 && panel.session == current_session,
            "panel/session mismatch"
        );
        let shell = Identity::read(unsafe { GetShellWindow() })?;
        ensure!(
            panel.pid == expected_explorer_pid && panel.pid == shell.pid,
            "panel no longer belongs to this session's Explorer"
        );
        ensure!(
            matches!(
                panel.class.as_str(),
                "TaskListThumbnailWnd" | "XamlExplorerHostIslandWindow"
            ),
            "unsupported Explorer panel class {}",
            panel.class
        );
        ensure!(
            unsafe { GetAncestor(window, GA_ROOT) } == window,
            "panel is not top-level"
        );
        ensure!(
            unsafe { IsWindowVisible(window) }.as_bool(),
            "panel is hidden"
        );
        ordinary_explorer(panel.pid)?;
        ensure!(
            unsafe { GetPropW(window, LEASE_PROPERTY) }.0.is_null(),
            "panel already has an AnyRemote activation lease"
        );
        let guid = unsafe { CoCreateGuid() }?;
        let cookie = u64::from_le_bytes(guid.data4) as usize;
        ensure!(cookie != 0, "activation cookie unavailable");
        let original = style(window)?;
        let mut lease = Self {
            panel,
            policy: StylePolicy::new(original),
            closed: false,
            cookie,
            marker_owned: false,
            log,
            _message_thread: PhantomData,
        };
        let outcome = (|| {
            ensure!(
                Identity::read(window)? == lease.panel,
                "panel identity changed before applying style"
            );
            ensure!(
                unsafe { GetPropW(window, LEASE_PROPERTY) }.0.is_null(),
                "another AnyRemote activation lease appeared"
            );
            unsafe { SetPropW(window, LEASE_PROPERTY, Some(HANDLE(cookie as *mut _))) }?;
            lease.marker_owned = true;
            lease.check_identity_and_marker()?;
            if lease.policy.added {
                set_style(window, lease.policy.apply(original))?;
            }
            lease.validate()?;
            Ok::<_, anyhow::Error>(())
        })();
        lease.record(
            "acquire",
            json!({"original_style":original,"added_bit":lease.policy.added,
            "success":outcome.is_ok(),"error":outcome.as_ref().err().map(|e|format!("{e:#}"))}),
        );
        outcome?;
        Ok(lease)
    }

    /// Recheck before accepting input. If another actor cleared NOACTIVATE or
    /// the native lifetime changed, reject input rather than silently reapply.
    pub(crate) fn validate(&self) -> Result<()> {
        ensure!(!self.closed, "panel activation lease closed");
        let window = self.panel.window();
        self.check_identity_and_marker()?;
        ensure!(
            unsafe { IsWindowVisible(window) }.as_bool(),
            "leased panel hidden"
        );
        ensure!(
            style(window)? & NOACTIVATE != 0,
            "leased NOACTIVATE bit was cleared"
        );
        Ok(())
    }

    /// Call only for a DESTROY event belonging to this lease's original native
    /// lifetime. A reused HWND must never receive the old window's restoration.
    pub(crate) fn destroyed(&mut self) {
        if !self.closed {
            self.closed = true;
            self.marker_owned = false;
            self.record("destroyed", json!({"style_write":false}));
        }
    }

    /// Return an error without forgetting ownership when restoration fails.
    /// The source can then reject more input and expose incomplete cleanup.
    pub(crate) fn close(&mut self, reason: &str) -> Result<()> {
        if self.closed {
            return Ok(());
        }
        let outcome = self.restore();
        self.record(
            "close",
            json!({"reason":reason,"success":outcome.is_ok(),
            "error":outcome.as_ref().err().map(|e|format!("{e:#}")),"closed":self.closed}),
        );
        outcome
    }

    fn restore(&mut self) -> Result<()> {
        if !self.marker_owned {
            self.closed = true;
            return Ok(());
        }
        let window = self.panel.window();
        let current = if unsafe { IsWindow(Some(window)) }.as_bool() {
            Some(Identity::read(window)?)
        } else {
            None
        };
        // Never read/write style on a window whose identity already changed.
        let marker_matches = self.marker_matches();
        let current_style = if current.as_ref() == Some(&self.panel) && marker_matches {
            style(window)?
        } else {
            0
        };
        match restore_action(
            &self.panel,
            current.as_ref(),
            marker_matches,
            self.policy,
            current_style,
        ) {
            RestoreAction::WindowGone => {
                self.closed = true;
                self.marker_owned = false;
                self.record("window_gone", json!({"style_write":false}));
            }
            RestoreAction::IdentityChanged => {
                self.closed = true;
                self.marker_owned = false;
                self.record(
                    "identity_retired",
                    json!({"style_write":false,
                    "current":current.map(|identity|identity.json())}),
                );
            }
            RestoreAction::LeaseChanged => {
                self.closed = true;
                self.marker_owned = false;
                self.record(
                    "lease_retired",
                    json!({"style_write":false,"property_write":false}),
                );
            }
            RestoreAction::Unchanged => {
                self.remove_marker()?;
            }
            RestoreAction::Write(restored) => {
                self.check_identity_and_marker()?;
                set_style(window, restored)?;
                self.check_identity_and_marker()?;
                ensure!(
                    style(window)? & NOACTIVATE == 0,
                    "NOACTIVATE restoration not confirmed"
                );
                self.remove_marker()?;
            }
        }
        Ok(())
    }

    fn marker_matches(&self) -> bool {
        self.marker_owned
            && unsafe { GetPropW(self.panel.window(), LEASE_PROPERTY) }.0 as usize == self.cookie
    }

    fn check_identity_and_marker(&self) -> Result<()> {
        ensure!(
            Identity::read(self.panel.window())? == self.panel,
            "panel activation identity changed"
        );
        ensure!(
            self.marker_matches(),
            "panel activation lease marker changed"
        );
        Ok(())
    }

    fn remove_marker(&mut self) -> Result<()> {
        self.check_identity_and_marker()?;
        let removed = unsafe { RemovePropW(self.panel.window(), LEASE_PROPERTY) }?;
        ensure!(
            removed.0 as usize == self.cookie,
            "removed lease marker did not match"
        );
        self.marker_owned = false;
        self.closed = true;
        Ok(())
    }

    fn record(&mut self, action: &str, detail: Value) {
        let _ = writeln!(
            self.log,
            "{}",
            json!({"event":"panel_activation_lease",
            "action":action,"panel":self.panel.json(),"lease_cookie":format!("{:x}",self.cookie),
            "marker_owned":self.marker_owned,"detail":detail})
        );
    }
}

impl Drop for PanelActivationLease {
    fn drop(&mut self) {
        if !self.closed {
            let result = self.close("drop");
            if let Err(error) = result {
                self.record(
                    "drop_cleanup_incomplete",
                    json!({"error":format!("{error:#}")}),
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn identity() -> Identity {
        Identity {
            hwnd: 42,
            pid: 100,
            thread: 200,
            session: 1,
            class: "TaskListThumbnailWnd".into(),
        }
    }

    #[test]
    fn owned_bit_is_removed_but_other_changes_survive() {
        let original = 0x80;
        let policy = StylePolicy::new(original);
        assert_eq!(policy.apply(original), original | NOACTIVATE);
        let changed = NOACTIVATE | 0x80000;
        assert_eq!(
            restore_action(&identity(), Some(&identity()), true, policy, changed),
            RestoreAction::Write(0x80000)
        );
    }

    #[test]
    fn preexisting_bit_and_later_external_clear_are_preserved() {
        let policy = StylePolicy::new(NOACTIVATE | 0x80);
        assert!(!policy.added);
        for current in [NOACTIVATE | 0x80000, 0x80000] {
            assert_eq!(
                restore_action(&identity(), Some(&identity()), true, policy, current),
                RestoreAction::Unchanged
            );
        }
    }

    #[test]
    fn already_cleared_owned_bit_needs_no_write() {
        assert_eq!(
            restore_action(
                &identity(),
                Some(&identity()),
                true,
                StylePolicy::new(0),
                0x80
            ),
            RestoreAction::Unchanged
        );
    }

    #[test]
    fn same_thread_hwnd_reuse_requires_the_original_lease_marker() {
        // PID, thread, class, session and numeric HWND can all be identical
        // after native handle reuse. Missing/different cookies still forbid
        // both style restoration and removal of another lease's property.
        for current_style in [NOACTIVATE | 0x80, 0x80] {
            assert_eq!(
                restore_action(
                    &identity(),
                    Some(&identity()),
                    false,
                    StylePolicy::new(0),
                    current_style,
                ),
                RestoreAction::LeaseChanged
            );
        }
    }

    #[test]
    fn destroyed_or_replaced_window_never_receives_a_style_write() {
        let original = identity();
        let policy = StylePolicy::new(0);
        assert_eq!(
            restore_action(&original, None, false, policy, NOACTIVATE),
            RestoreAction::WindowGone
        );
        let mut replacements = Vec::new();
        let mut value = original.clone();
        value.hwnd += 1;
        replacements.push(value);
        let mut value = original.clone();
        value.pid += 1;
        replacements.push(value);
        let mut value = original.clone();
        value.thread += 1;
        replacements.push(value);
        let mut value = original.clone();
        value.session += 1;
        replacements.push(value);
        let mut value = original.clone();
        value.class = "Other".into();
        replacements.push(value);
        for replacement in replacements {
            assert_eq!(
                restore_action(&original, Some(&replacement), true, policy, NOACTIVATE),
                RestoreAction::IdentityChanged
            );
        }
    }
}
