//! Client-side native Windows System Media Transport Controls (SMTC) bridge.
//!
//! Mirrors remote host media sessions into the local Windows Global SMTC via
//! `ISystemMediaTransportControlsInterop::GetForWindow`. Because hardware
//! media keys (`VK_MEDIA_PLAY_PAUSE`, `VK_MEDIA_NEXT_TRACK`, etc.) are kept
//! strictly local on the client, Windows itself automatically arbitrates
//! between local client media apps and mirrored remote apps according to
//! real-time playback activity.

use super::MediaInvoker;
use anyremote_session::{MediaControlAction, WindowMediaControls};
use std::sync::{Arc, Mutex};
use windows::{
    Foundation::TypedEventHandler,
    Media::{
        MediaPlaybackStatus, MediaPlaybackType, SystemMediaTransportControls,
        SystemMediaTransportControlsButton, SystemMediaTransportControlsButtonPressedEventArgs,
    },
    Win32::{
        Foundation::HWND,
        System::WinRT::ISystemMediaTransportControlsInterop,
        UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, GetWindowTextLengthW, GetWindowTextW, WS_POPUP,
        },
    },
    core::{HSTRING, Result, w},
};

pub(super) struct WindowSmtc {
    smtc: SystemMediaTransportControls,
    button_token: i64,
    invoker: Arc<Mutex<Option<MediaInvoker>>>,
    active: bool,
}

impl WindowSmtc {
    pub(super) fn new(hwnd: HWND, invoker: Option<MediaInvoker>) -> Result<Self> {
        let interop: ISystemMediaTransportControlsInterop = windows::core::factory::<
            SystemMediaTransportControls,
            ISystemMediaTransportControlsInterop,
        >()?;
        // SAFETY: `hwnd` is a live top-level window owned by the current process.
        let smtc: SystemMediaTransportControls = unsafe { interop.GetForWindow(hwnd)? };
        let shared_invoker = Arc::new(Mutex::new(invoker));
        let callback_invoker = Arc::clone(&shared_invoker);
        let handler = TypedEventHandler::<
            SystemMediaTransportControls,
            SystemMediaTransportControlsButtonPressedEventArgs,
        >::new(move |_, args| {
            let Some(args) = args.as_ref() else {
                return Ok(());
            };
            let action = match args.Button()? {
                SystemMediaTransportControlsButton::Play => Some(MediaControlAction::Play),
                SystemMediaTransportControlsButton::Pause => Some(MediaControlAction::Pause),
                SystemMediaTransportControlsButton::Stop => Some(MediaControlAction::Stop),
                SystemMediaTransportControlsButton::Next => Some(MediaControlAction::Next),
                SystemMediaTransportControlsButton::Previous => Some(MediaControlAction::Previous),
                _ => None,
            };
            if let Some(action) = action {
                let target = callback_invoker
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone();
                if let Some(invoke) = target {
                    invoke(action);
                }
            }
            Ok(())
        });
        let button_token = smtc.ButtonPressed(&handler)?;
        Ok(Self {
            smtc,
            button_token,
            invoker: shared_invoker,
            active: false,
        })
    }

    pub(super) fn set_invoker(&self, invoker: Option<MediaInvoker>) {
        *self.invoker.lock().unwrap_or_else(|e| e.into_inner()) = invoker;
    }

    pub(super) fn apply(
        &mut self,
        hwnd: HWND,
        controls: Option<&WindowMediaControls>,
    ) -> Result<()> {
        let Some(ctrl) = controls else {
            return self.clear();
        };
        let enabled = ctrl.can_play_pause || ctrl.can_next || ctrl.can_previous;
        if !enabled {
            return self.clear();
        }
        self.smtc.SetIsEnabled(true)?;
        self.smtc.SetIsPlayEnabled(ctrl.can_play_pause)?;
        self.smtc.SetIsPauseEnabled(ctrl.can_play_pause)?;
        self.smtc.SetIsStopEnabled(ctrl.can_play_pause)?;
        self.smtc.SetIsNextEnabled(ctrl.can_next)?;
        self.smtc.SetIsPreviousEnabled(ctrl.can_previous)?;
        self.smtc.SetPlaybackStatus(if ctrl.playing {
            MediaPlaybackStatus::Playing
        } else {
            MediaPlaybackStatus::Paused
        })?;
        let updater = self.smtc.DisplayUpdater()?;
        updater.SetType(MediaPlaybackType::Music)?;
        let fallback_title = window_title(hwnd);
        let title = ctrl
            .title
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .or(fallback_title.as_deref())
            .unwrap_or("AnyRemote");
        let artist = ctrl.artist.as_deref().unwrap_or("");
        let props = updater.MusicProperties()?;
        props.SetTitle(&HSTRING::from(title))?;
        props.SetArtist(&HSTRING::from(artist))?;
        updater.Update()?;
        self.active = true;
        Ok(())
    }

    pub(super) fn clear(&mut self) -> Result<()> {
        if !self.active {
            return Ok(());
        }
        self.active = false;
        let _ = self.smtc.SetPlaybackStatus(MediaPlaybackStatus::Closed);
        let _ = self.smtc.SetIsEnabled(false);
        if let Ok(updater) = self.smtc.DisplayUpdater() {
            let _ = updater.ClearAll();
            let _ = updater.Update();
        }
        Ok(())
    }
}

impl Drop for WindowSmtc {
    fn drop(&mut self) {
        *self.invoker.lock().unwrap_or_else(|e| e.into_inner()) = None;
        let _ = self.clear();
        let _ = self.smtc.RemoveButtonPressed(self.button_token);
    }
}

/// Hidden top-level owner HWND that publishes SMTC for remote media sessions
/// whose source window is not currently mapped on the client (for example full
/// desktop mode or a player minimized to the remote tray).
pub(super) struct FallbackProxy {
    hwnd: HWND,
    smtc: WindowSmtc,
    last_controls: Option<WindowMediaControls>,
}

impl FallbackProxy {
    pub(super) fn new() -> Result<Self> {
        // SAFETY: private hidden top-level WS_POPUP owned by this STA thread
        // so Windows SMTC can associate a fallback session without creating a
        // visible window or taskbar button.
        let hwnd = unsafe {
            CreateWindowExW(
                Default::default(),
                w!("STATIC"),
                w!("AnyRemote Media"),
                WS_POPUP,
                0,
                0,
                0,
                0,
                None,
                None,
                None,
                None,
            )?
        };
        let smtc = match WindowSmtc::new(hwnd, None) {
            Ok(smtc) => smtc,
            Err(error) => {
                // SAFETY: clean up the freshly created private HWND on failure.
                let _ = unsafe { DestroyWindow(hwnd) };
                return Err(error);
            }
        };
        Ok(Self {
            hwnd,
            smtc,
            last_controls: None,
        })
    }

    pub(super) fn sync(
        &mut self,
        selected: Option<(WindowMediaControls, MediaInvoker)>,
    ) -> Result<()> {
        match selected {
            Some((ctrl, invoker)) => {
                self.smtc.set_invoker(Some(invoker));
                if self.last_controls.as_ref() != Some(&ctrl) {
                    self.smtc.apply(self.hwnd, Some(&ctrl))?;
                    self.last_controls = Some(ctrl);
                }
                Ok(())
            }
            None => {
                self.smtc.set_invoker(None);
                if self.last_controls.take().is_some() {
                    self.smtc.clear()?;
                }
                Ok(())
            }
        }
    }
}

impl Drop for FallbackProxy {
    fn drop(&mut self) {
        self.smtc.set_invoker(None);
        let _ = self.smtc.clear();
        // SAFETY: `self.hwnd` is exclusively owned by this FallbackProxy on the STA.
        let _ = unsafe { DestroyWindow(self.hwnd) };
    }
}

fn window_title(hwnd: HWND) -> Option<String> {
    // SAFETY: read-only synchronous title query on an owned HWND.
    let len = unsafe { GetWindowTextLengthW(hwnd) };
    if len <= 0 {
        return None;
    }
    let mut buf = vec![0u16; (len as usize) + 1];
    // SAFETY: buffer is sized for `len + 1` UTF-16 code units.
    let copied = unsafe { GetWindowTextW(hwnd, &mut buf) };
    if copied <= 0 {
        return None;
    }
    let text = String::from_utf16_lossy(&buf[..copied as usize]);
    let trimmed = text.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::Duration;
    use windows::{
        Media::Control::{
            GlobalSystemMediaTransportControlsSessionManager,
            GlobalSystemMediaTransportControlsSessionPlaybackStatus,
        },
        Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize},
    };

    #[test]
    fn client_smtc_publishes_to_windows_and_routes_transport_buttons_back() {
        // SAFETY: balance STA init/uninit within this unit test thread.
        let com_ok = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_ok() };
        struct ComGuard(bool);
        impl Drop for ComGuard {
            fn drop(&mut self) {
                if self.0 {
                    // SAFETY: balances successful CoInitializeEx on this thread.
                    unsafe { CoUninitialize() };
                }
            }
        }
        let _com = ComGuard(com_ok);

        let mut proxy = FallbackProxy::new().expect("create hidden SMTC fallback proxy");
        let (tx, rx) = mpsc::channel();
        let invoker: MediaInvoker = Arc::new(move |action| {
            let _ = tx.send(action);
        });
        let marker_title = format!("AnyRemote-SMTC-Test-{}", std::process::id());
        let controls = WindowMediaControls {
            window_id: 42,
            playing: true,
            can_previous: true,
            can_play_pause: true,
            can_next: true,
            title: Some(marker_title.clone()),
            artist: Some("Test Artist".into()),
        };
        proxy
            .sync(Some((controls, invoker)))
            .expect("publish SMTC state");

        // Wait briefly for Windows Global SMTC to register the new session,
        // verify PlaybackStatus + Title, and fire Pause + Next through the OS.
        let manager = GlobalSystemMediaTransportControlsSessionManager::RequestAsync()
            .expect("request global SMTC manager")
            .join()
            .expect("open global SMTC manager");
        let mut found = None;
        for _ in 0..30 {
            if let Ok(list) = manager.GetSessions() {
                for i in 0..list.Size().unwrap_or(0) {
                    let Ok(session) = list.GetAt(i) else { continue };
                    let title = session
                        .TryGetMediaPropertiesAsync()
                        .ok()
                        .and_then(|op| op.join().ok())
                        .and_then(|p| p.Title().ok())
                        .map(|s| s.to_string());
                    if title.as_deref() == Some(marker_title.as_str()) {
                        found = Some(session);
                        break;
                    }
                }
            }
            if found.is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }

        let session = found.expect("Windows Global SMTC must observe bridged remote session");
        let status = session
            .GetPlaybackInfo()
            .expect("read playback info")
            .PlaybackStatus()
            .expect("read playback status");
        assert_eq!(
            status,
            GlobalSystemMediaTransportControlsSessionPlaybackStatus::Playing
        );

        let _ = session
            .TryPauseAsync()
            .expect("request OS SMTC pause")
            .join();
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(2))
                .expect("ButtonPressed must fire Pause"),
            MediaControlAction::Pause
        );

        let _ = session
            .TrySkipNextAsync()
            .expect("request OS SMTC next")
            .join();
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(2))
                .expect("ButtonPressed must fire Next"),
            MediaControlAction::Next
        );

        proxy.sync(None).expect("clear SMTC state cleanly");
    }
}
