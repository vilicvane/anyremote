//! A modeless, native Windows dialog. The same HWND owns the system chooser
//! after consent and is kept alive by its dedicated message thread.
use anyremote_windows_passkey::{OperationKind, Reject, Summary};
use std::{cell::Cell, time::Instant};
use windows::{
    Win32::{
        Foundation::{HANDLE, HWND, LPARAM, WAIT_FAILED, WPARAM},
        System::{
            Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize},
            LibraryLoader::GetModuleHandleW,
        },
        UI::{
            Input::KeyboardAndMouse::{EnableWindow, SetFocus},
            WindowsAndMessaging::*,
        },
    },
    core::w,
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Decision {
    Wait,
    Allow,
    Deny,
}
thread_local! { static DECISION:Cell<Decision>=const {Cell::new(Decision::Wait)}; }
const ALLOW: i32 = 101;
const SUMMARY: i32 = 102;

pub(super) struct Window {
    hwnd: HWND,
    _apartment: Apartment,
}
struct Apartment;
impl Drop for Apartment {
    fn drop(&mut self) {
        // SAFETY: balances the successful initialization on this owner thread.
        unsafe { CoUninitialize() };
    }
}
impl Window {
    pub(super) fn new(peer: &super::Peer, summary: &Summary) -> Result<Self, Reject> {
        // SAFETY: this is a dedicated STA thread with one owned message pump.
        unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }
            .ok()
            .map_err(|_| Reject::Unsupported)?;
        let apartment = Apartment;
        let zh = crate::ui_locale().is_zh();
        let prompt = match (zh, summary.kind) {
            (true, OperationKind::Create) => "为远端请求创建通行密钥？",
            (true, OperationKind::Get) => "允许远端请求使用本机通行密钥？",
            (false, OperationKind::Create) => "Create a passkey for this remote request?",
            (false, OperationKind::Get) => "Allow this remote request to use a local passkey?",
        };
        let details = if zh {
            format!(
                "远端设备\r\n{}\r\n\r\n依赖方（RP）\r\n{}\r\n\r\n来源（Origin）\r\n{}\r\n\r\n远端证书 SHA-256\r\n{}",
                peer.address, summary.rp_id, summary.origin, peer.fingerprint
            )
        } else {
            format!(
                "Remote Device\r\n{}\r\n\r\nRelying Party (RP)\r\n{}\r\n\r\nOrigin\r\n{}\r\n\r\nRemote Certificate SHA-256\r\n{}",
                peer.address, summary.rp_id, summary.origin, peer.fingerprint
            )
        };
        DECISION.set(Decision::Wait);
        let template = Template::new(zh, prompt, &details);
        // SAFETY: template is DWORD-aligned and contains all complete controls.
        // User32 copies it synchronously. Callback has static lifetime and does
        // not retain pointers into the template or the request.
        let hwnd = unsafe {
            let module = GetModuleHandleW(None).map_err(|_| Reject::Unsupported)?;
            CreateDialogIndirectParamW(
                Some(module.into()),
                template.0.as_ptr().cast(),
                None,
                Some(procedure),
                LPARAM(0),
            )
        }
        .map_err(|_| Reject::Unsupported)?;
        // SAFETY: showing and setting the default keyboard focus uses exclusively
        // our own top-level dialog. There is no system-wide foreground override.
        unsafe {
            let _ = ShowWindow(hwnd, SW_SHOWNORMAL);
            // A background-launched client may inherit STARTF_USESHOWWINDOW /
            // SW_HIDE. The first ShowWindow then leaves this new dialog hidden.
            if !IsWindowVisible(hwnd).as_bool()
                && (SetWindowPos(
                    hwnd,
                    None,
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_SHOWWINDOW,
                )
                .is_err()
                    || !IsWindowVisible(hwnd).as_bool())
            {
                let _ = DestroyWindow(hwnd);
                return Err(Reject::Unsupported);
            }
            if let Ok(cancel) = GetDlgItem(Some(hwnd), IDCANCEL.0) {
                let _ = SetFocus(Some(cancel));
            }
        }
        Ok(Self {
            hwnd,
            _apartment: apartment,
        })
    }
    pub(super) fn hwnd(&self) -> HWND {
        self.hwnd
    }
    pub(super) fn decision(&self) -> Decision {
        DECISION.get()
    }
    pub(super) fn hide(&self) {
        // SAFETY: called on the owner thread while the HWND is live.
        unsafe {
            if IsWindowVisible(self.hwnd).as_bool() {
                let _ = ShowWindow(self.hwnd, SW_HIDE);
            }
        }
    }
    pub(super) fn authenticating(&self) {
        // SAFETY: only our own dialog controls are modified, synchronously.
        unsafe {
            if let Ok(allow) = GetDlgItem(Some(self.hwnd), ALLOW) {
                let _ = EnableWindow(allow, false);
            }
            let msg = if crate::ui_locale().is_zh() {
                w!("请在 Windows 安全中心完成验证")
            } else {
                w!("Complete verification in Windows Security")
            };
            let _ = SetDlgItemTextW(self.hwnd, SUMMARY, msg);
        }
    }
    pub(super) fn pump(&self, wake: &[HANDLE], deadline: Option<Instant>) -> Result<(), Reject> {
        let before = self.decision();
        // SAFETY: this thread owns the dialog, queue, MSG storage, and keeps the
        // wake event alive across the wait. A bounded drain preserves deadlines.
        unsafe {
            let mut msg = MSG::default();
            for _ in 0..64 {
                if !PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    break;
                }
                if msg.message == WM_QUIT {
                    return Err(Reject::Cancelled);
                }
                if !IsDialogMessageW(self.hwnd, &msg).as_bool() {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
                if self.decision() != before {
                    return Ok(());
                }
            }
            // PeekMessage can dispatch sent messages even when no posted
            // message is returned (e.g. accessibility invokes a button).
            if self.decision() != before {
                return Ok(());
            }
            let wait = deadline.map_or(u32::MAX, |end| {
                end.saturating_duration_since(Instant::now())
                    .as_millis()
                    .min(u128::from(u32::MAX - 1)) as u32
            });
            if MsgWaitForMultipleObjectsEx(Some(wake), wait, QS_ALLINPUT, MWMO_INPUTAVAILABLE)
                == WAIT_FAILED
            {
                return Err(Reject::Cancelled);
            }
        }
        Ok(())
    }
}
impl Drop for Window {
    fn drop(&mut self) {
        // SAFETY: no worker still uses this HWND; destroyed once on its own thread.
        let _ = unsafe { DestroyWindow(self.hwnd) };
    }
}

unsafe extern "system" fn procedure(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> isize {
    match message {
        WM_INITDIALOG => {
            // SAFETY: standard dialog controls already exist during initialization.
            unsafe {
                SendMessageW(hwnd, DM_SETDEFID, Some(WPARAM(IDCANCEL.0 as usize)), None);
                if let Ok(cancel) = GetDlgItem(Some(hwnd), IDCANCEL.0) {
                    let _ = SetFocus(Some(cancel));
                }
            }
            0 // Explicitly set initial focus to Deny.
        }
        WM_CLOSE => {
            DECISION.set(Decision::Deny);
            1
        }
        WM_COMMAND => {
            let id = (wparam.0 & 0xffff) as i32;
            if id == IDCANCEL.0 {
                DECISION.set(Decision::Deny);
                return 1;
            }
            // A valid allowance must originate from this particular button. It
            // has no default or accelerator; Enter on initial focus declines.
            if id == ALLOW
                && wparam.0 >> 16 == 0
                && lparam.0 != 0
                && DECISION.get() == Decision::Wait
            {
                // SAFETY: lookup scoped to this live, self-owned dialog.
                if unsafe { GetDlgItem(Some(hwnd), ALLOW) }
                    .is_ok_and(|button| button.0 as isize == lparam.0)
                {
                    DECISION.set(Decision::Allow);
                }
            }
            1
        }
        _ => 0,
    }
}

// Standard DLGTEMPLATE uses 16-bit, variable-length records with each control
// aligned to a DWORD. DLU sizes and a dialog font scale with the local DPI.
struct Template(Vec<u32>);
impl Template {
    fn new(zh: bool, prompt: &str, details: &str) -> Self {
        fn word(bytes: &mut Vec<u8>, v: u16) {
            bytes.extend(v.to_le_bytes());
        }
        fn dword(bytes: &mut Vec<u8>, v: u32) {
            bytes.extend(v.to_le_bytes());
        }
        fn wide(bytes: &mut Vec<u8>, s: &str) {
            for c in s.encode_utf16().chain(Some(0)) {
                word(bytes, c);
            }
        }
        fn item(bytes: &mut Vec<u8>, rect: [u16; 4], id: u16, class: u16, style: u32, label: &str) {
            while !bytes.len().is_multiple_of(4) {
                bytes.push(0);
            }
            dword(bytes, WS_CHILD.0 | WS_VISIBLE.0 | style);
            dword(bytes, 0);
            for value in rect {
                word(bytes, value);
            }
            word(bytes, id);
            word(bytes, 0xffff);
            word(bytes, class);
            wide(bytes, label);
            word(bytes, 0);
        }
        let mut bytes = Vec::new();
        dword(
            &mut bytes,
            WS_CAPTION.0
                | WS_SYSMENU.0
                | WS_POPUP.0
                | (DS_CENTER | DS_MODALFRAME | DS_SETFONT) as u32,
        );
        dword(&mut bytes, 0);
        for v in [4, 0, 0, 340, 176, 0, 0] {
            word(&mut bytes, v);
        }
        wide(
            &mut bytes,
            if zh {
                "AnyRemote · 通行密钥"
            } else {
                "AnyRemote · Passkey"
            },
        );
        word(&mut bytes, 9);
        wide(&mut bytes, "Segoe UI");
        item(
            &mut bytes,
            [12, 10, 316, 13],
            SUMMARY as u16,
            0x82,
            0,
            prompt,
        );
        item(
            &mut bytes,
            [12, 29, 316, 113],
            103,
            0x81,
            (ES_MULTILINE | ES_READONLY | ES_AUTOVSCROLL) as u32 | WS_VSCROLL.0 | WS_TABSTOP.0,
            details,
        );
        item(
            &mut bytes,
            [172, 150, 72, 17],
            IDCANCEL.0 as u16,
            0x80,
            BS_DEFPUSHBUTTON as u32 | WS_TABSTOP.0,
            if zh { "拒绝" } else { "Deny" },
        );
        item(
            &mut bytes,
            [250, 150, 78, 17],
            ALLOW as u16,
            0x80,
            BS_PUSHBUTTON as u32 | WS_TABSTOP.0,
            if zh {
                "仅允许这一次"
            } else {
                "Allow once"
            },
        );
        bytes.resize(bytes.len().next_multiple_of(4), 0);
        Self(
            bytes
                .as_chunks::<4>()
                .0
                .iter()
                .copied()
                .map(u32::from_le_bytes)
                .collect(),
        )
    }
}
