//! Each native HWND owns its HICON, Explorer progress, lazy SMTC
//! thumbnail toolbar, and client-side Windows SMTC session on the viewer STA.
//! Remote updates carry a connection-qualified window identity.
use super::{
    taskbar,
    windows::{Icon, window_icon_edges},
};
#[path = "mapped_smtc.rs"]
mod smtc;
use anyremote_session::{
    MediaControlAction, TaskbarProgress, TaskbarState, WindowAsset, WindowAssetKind, WindowBitmap,
    WindowMediaControls,
};
use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, HashMap},
    rc::Rc,
    sync::{Arc, Mutex, OnceLock},
};
use windows::{
    Win32::{
        Foundation::{E_FAIL, HWND, LPARAM, LRESULT, WPARAM},
        System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance},
        UI::{
            Shell::{
                DefSubclassProc, ITaskbarList3, RemoveWindowSubclass, SetWindowSubclass,
                TBPF_ERROR, TBPF_INDETERMINATE, TBPF_NOPROGRESS, TBPF_NORMAL, TBPF_PAUSED, TBPFLAG,
                THB_FLAGS, THB_ICON, THB_TOOLTIP, THBF_DISABLED, THBF_ENABLED, THBF_HIDDEN,
                THBN_CLICKED, THUMBBUTTON, TaskbarList,
            },
            WindowsAndMessaging::{
                FLASHW_TRAY, FLASHWINFO, FlashWindowEx, GA_ROOTOWNER, GetAncestor,
                GetForegroundWindow, IsWindowVisible, PostMessageW, RegisterWindowMessageW, WM_APP,
                WM_COMMAND, WM_DPICHANGED, WM_NCDESTROY,
            },
        },
    },
    core::{Error, Result, w},
};

const SUBCLASS: usize = 0x4156;
const WM_REFRESH_REMOTE_ICON: u32 = WM_APP + 0x55;
const BTN_PREVIOUS: u32 = 0xa201;
const BTN_PLAY_PAUSE: u32 = 0xa202;
const BTN_NEXT: u32 = 0xa203;

static VIEWER_BACKENDS: OnceLock<Mutex<HashMap<isize, String>>> = OnceLock::new();

fn viewer_backends() -> &'static Mutex<HashMap<isize, String>> {
    VIEWER_BACKENDS.get_or_init(|| Mutex::new(HashMap::new()))
}

pub(super) fn refresh_backend_icons(backend_id: &str) {
    let targets: Vec<isize> = viewer_backends()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .filter_map(|(&hwnd, id)| (id == backend_id).then_some(hwnd))
        .collect();
    for raw in targets {
        // SAFETY: PostMessageW safely delivers our private icon-refresh notice
        // to each registered viewer HWND on its owning STA thread.
        unsafe {
            let _ = PostMessageW(
                Some(HWND(raw as *mut _)),
                WM_REFRESH_REMOTE_ICON,
                WPARAM(0),
                LPARAM(0),
            );
        }
    }
}

pub(super) type MediaInvoker = Arc<dyn Fn(MediaControlAction) + Send + Sync>;

const MAX_CACHED_MAPPED_ICONS: usize = 128;

thread_local! {
    static MAPPED: RefCell<BTreeMap<isize,Rc<Mapped>>> = const { RefCell::new(BTreeMap::new()) };
    static KEY_ICONS: RefCell<HashMap<String, WindowBitmap>> = RefCell::new(HashMap::new());
    static UNMAPPED_SMTC: RefCell<Option<smtc::FallbackProxy>> = const { RefCell::new(None) };
    static LAST_REMOTE_CONTROLS: RefCell<Vec<(String, WindowMediaControls, MediaInvoker)>> =
        const { RefCell::new(Vec::new()) };
}

struct Mapped {
    hwnd: HWND,
    created_message: u32,
    backend_id: RefCell<String>,
    key: RefCell<Option<String>>,
    source_icon: RefCell<Option<WindowBitmap>>,
    fallback: RefCell<Rc<Icon>>,
    icon: RefCell<Option<Rc<Icon>>>,
    taskbar: RefCell<Option<ITaskbarList3>>,
    progress: Cell<Option<TaskbarProgress>>,
    media_controls: RefCell<Option<WindowMediaControls>>,
    thumbbar_added: Cell<bool>,
    media_icons: RefCell<Option<[taskbar::Icon; 4]>>,
    media_invoker: RefCell<Option<MediaInvoker>>,
    smtc: RefCell<Option<smtc::WindowSmtc>>,
}

fn progress_value(progress: Option<TaskbarProgress>) -> (TBPFLAG, Option<(u64, u64)>) {
    let Some(progress) = progress else {
        return (TBPF_NOPROGRESS, None);
    };
    let state = match progress.state {
        TaskbarState::None => return (TBPF_NOPROGRESS, None),
        TaskbarState::Indeterminate => return (TBPF_INDETERMINATE, None),
        TaskbarState::Normal => TBPF_NORMAL,
        TaskbarState::Paused => TBPF_PAUSED,
        TaskbarState::Error => TBPF_ERROR,
    };
    match progress.value {
        Some(value) if value.total > 0 && value.completed <= value.total => {
            (state, Some((value.completed, value.total)))
        }
        _ => (TBPF_NOPROGRESS, None),
    }
}

fn thumbbar_action(wparam: WPARAM) -> Option<MediaControlAction> {
    if ((wparam.0 >> 16) & 0xffff) as u32 != THBN_CLICKED {
        return None;
    }
    match (wparam.0 & 0xffff) as u32 {
        BTN_PREVIOUS => Some(MediaControlAction::Previous),
        BTN_PLAY_PAUSE => Some(MediaControlAction::PlayPause),
        BTN_NEXT => Some(MediaControlAction::Next),
        _ => None,
    }
}

fn button_flags(
    controls: Option<&WindowMediaControls>,
) -> [windows::Win32::UI::Shell::THUMBBUTTONFLAGS; 3] {
    let Some(c) = controls else {
        return [THBF_HIDDEN, THBF_HIDDEN, THBF_HIDDEN];
    };
    let flag = |enabled| if enabled { THBF_ENABLED } else { THBF_DISABLED };
    [
        flag(c.can_previous),
        flag(c.can_play_pause),
        flag(c.can_next),
    ]
}

impl Mapped {
    fn build_fallback_icon(hwnd: HWND, backend_id: &str, is_desktop: bool) -> Result<Icon> {
        let appearance = crate::icons::remote_appearance(backend_id);
        let (big_edge, small_edge) = window_icon_edges(hwnd);
        if is_desktop {
            let big = crate::icons::render_remote_mark(&appearance, big_edge);
            let small = crate::icons::render_remote_mark(&appearance, small_edge);
            return Icon::from_pair(&big, &small);
        }
        let fallback = crate::icons::fallback();
        let big = crate::icons::mapped_for_remote(&fallback, &appearance, big_edge)
            .expect("embedded fallback icon");
        let small = crate::icons::mapped_for_remote(&fallback, &appearance, small_edge)
            .expect("embedded fallback icon");
        Icon::from_pair(&big, &small)
    }

    fn build_source_icon(hwnd: HWND, backend_id: &str, bitmap: &WindowBitmap) -> Result<Icon> {
        let appearance = crate::icons::remote_appearance(backend_id);
        let (big_edge, small_edge) = window_icon_edges(hwnd);
        let source = tauri::image::Image::new(&bitmap.rgba, bitmap.width, bitmap.height);
        let big =
            crate::icons::mapped_for_remote(&source, &appearance, big_edge).ok_or_else(|| {
                Error::new(
                    windows::Win32::Foundation::E_INVALIDARG,
                    "Invalid remote icon",
                )
            })?;
        let small =
            crate::icons::mapped_for_remote(&source, &appearance, small_edge).ok_or_else(|| {
                Error::new(
                    windows::Win32::Foundation::E_INVALIDARG,
                    "Invalid remote icon",
                )
            })?;
        Icon::from_pair(&big, &small)
    }

    fn set_icon(&self, icon: Option<Rc<Icon>>) {
        let fallback = self.fallback.borrow().clone();
        let new_icon = icon.as_ref().unwrap_or(&fallback).clone();
        // Both prior handles stay owned until both WM_SETICON calls return.
        new_icon.set_on(self.hwnd);
        self.icon.replace(icon);
    }

    fn refresh_icon(&self) -> Result<()> {
        let backend_id = self.backend_id.borrow().clone();
        let is_desktop = self.key.borrow().is_none();
        let new_fallback = Rc::new(Self::build_fallback_icon(
            self.hwnd,
            &backend_id,
            is_desktop,
        )?);
        let source = self.source_icon.borrow().clone();
        let new_icon = source
            .as_ref()
            .filter(|_| !is_desktop)
            .map(|bitmap| Self::build_source_icon(self.hwnd, &backend_id, bitmap).map(Rc::new))
            .transpose()?;
        let active = new_icon.as_ref().unwrap_or(&new_fallback).clone();
        active.set_on(self.hwnd);
        self.fallback.replace(new_fallback);
        self.icon.replace(new_icon);
        Ok(())
    }

    fn build_thumb_buttons(
        &self,
        controls: Option<&WindowMediaControls>,
    ) -> Result<[THUMBBUTTON; 3]> {
        if self.media_icons.borrow().is_none() {
            let icons = [
                taskbar::make_icon(0)?,
                taskbar::make_icon(1)?,
                taskbar::make_icon(2)?,
                taskbar::make_icon(3)?,
            ];
            self.media_icons.replace(Some(icons));
        }
        let guard = self.media_icons.borrow();
        let icons = guard.as_ref().expect("media icons initialized");
        let playing = controls.is_some_and(|c| c.playing);
        let flags = button_flags(controls);
        let zh = anyremote_debug_client::ui_locale().is_zh();
        let (prev_tip, toggle_tip, next_tip) = if zh {
            ("上一曲", if playing { "暂停" } else { "播放" }, "下一曲")
        } else {
            ("Previous", if playing { "Pause" } else { "Play" }, "Next")
        };
        let specs = [
            (BTN_PREVIOUS, prev_tip, 0usize, flags[0]),
            (
                BTN_PLAY_PAUSE,
                toggle_tip,
                if playing { 2 } else { 1 },
                flags[1],
            ),
            (BTN_NEXT, next_tip, 3usize, flags[2]),
        ];
        Ok(specs.map(|(id, tooltip, icon_idx, dw_flags)| {
            let mut button = THUMBBUTTON {
                dwMask: THB_ICON | THB_TOOLTIP | THB_FLAGS,
                iId: id,
                hIcon: icons[icon_idx].raw(),
                dwFlags: dw_flags,
                ..Default::default()
            };
            for (slot, code) in button.szTip.iter_mut().zip(tooltip.encode_utf16()) {
                *slot = code;
            }
            button
        }))
    }

    fn update_window_smtc(&self) {
        let controls = self.media_controls.borrow().clone();
        let invoker = self.media_invoker.borrow().clone();
        let mut slot = self.smtc.borrow_mut();
        if let Some(ctrl) = controls.as_ref() {
            if slot.is_none() {
                match smtc::WindowSmtc::new(invoker.clone()) {
                    Ok(instance) => *slot = Some(instance),
                    Err(error) => {
                        diagnostic!("Cannot create mapped window SMTC bridge: {error}");
                        return;
                    }
                }
            }
            if let Some(instance) = slot.as_mut() {
                instance.set_invoker(invoker);
                if let Err(error) = instance.apply(Some(self.hwnd), Some(ctrl)) {
                    diagnostic!("Cannot update mapped window SMTC bridge: {error}");
                }
            }
        } else if let Some(instance) = slot.as_mut() {
            instance.set_invoker(None);
            let _ = instance.clear();
        }
    }

    fn update_media_controls(&self) -> Result<()> {
        self.update_window_smtc();
        let Some(taskbar) = self.taskbar.borrow().clone() else {
            return Ok(());
        };
        let controls = self.media_controls.borrow().clone();
        if !self.thumbbar_added.get() {
            // Lazy install: never reserve a thumbnail toolbar slot on non-media
            // windows until SMTC actually publishes active controls for it.
            if controls.is_none() {
                return Ok(());
            }
            let buttons = self.build_thumb_buttons(controls.as_ref())?;
            // SAFETY: invoked on the owning STA after TaskbarButtonCreated;
            // ThumbBarAddButtons is called at most once per taskbar button epoch.
            unsafe {
                taskbar.ThumbBarAddButtons(self.hwnd, &buttons)?;
            }
            self.thumbbar_added.set(true);
            return Ok(());
        }
        let buttons = self.build_thumb_buttons(controls.as_ref())?;
        // SAFETY: toolbar was already added on this HWND with stable button IDs.
        unsafe { taskbar.ThumbBarUpdateButtons(self.hwnd, &buttons) }
    }

    fn update_progress(&self) -> Result<()> {
        let Some(taskbar) = self.taskbar.borrow().clone() else {
            return Ok(());
        };
        let (state, fraction) = progress_value(self.progress.get());
        // SAFETY: Explorer announced this button. The HWND and COM interface
        // belong to this viewer STA. The original u64 fraction is preserved.
        unsafe {
            if let Some((done, total)) = fraction {
                taskbar.SetProgressValue(self.hwnd, done, total)?;
            }
            taskbar.SetProgressState(self.hwnd, state)
        }
    }

    fn button_created(&self) -> Result<()> {
        self.taskbar.take();
        self.thumbbar_added.set(false);
        // SAFETY: this is the owning STA responding to TaskbarButtonCreated.
        let taskbar: ITaskbarList3 = unsafe {
            let list: ITaskbarList3 = CoCreateInstance(&TaskbarList, None, CLSCTX_INPROC_SERVER)?;
            list.HrInit()?;
            list
        };
        self.taskbar.replace(Some(taskbar));
        self.update_progress()?;
        self.update_media_controls()
    }
}

pub(super) fn bind(
    hwnd: HWND,
    backend_id: &str,
    key: Option<&str>,
    invoker: Option<MediaInvoker>,
) -> Result<()> {
    viewer_backends()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(hwnd.0 as isize, backend_id.to_owned());
    let existing = MAPPED.with_borrow(|windows| windows.get(&(hwnd.0 as isize)).cloned());
    let mapped = if let Some(mapped) = existing {
        let backend_changed = mapped.backend_id.borrow().as_str() != backend_id;
        if backend_changed {
            mapped.backend_id.replace(backend_id.to_owned());
        }
        if mapped.key.borrow().as_deref() == key {
            mapped.media_invoker.replace(invoker);
            mapped.update_window_smtc();
            if backend_changed {
                let _ = mapped.refresh_icon();
            }
            refresh_unmapped_smtc();
            return Ok(());
        }
        mapped
    } else {
        // SAFETY: identity is installed on the viewer thread before its first show.
        let created_message = unsafe { RegisterWindowMessageW(w!("TaskbarButtonCreated")) };
        if created_message == 0 {
            return Err(Error::from_thread());
        }
        let fallback = Rc::new(Mapped::build_fallback_icon(
            hwnd,
            backend_id,
            key.is_none(),
        )?);
        let mapped = Rc::new(Mapped {
            hwnd,
            created_message,
            backend_id: RefCell::new(backend_id.to_owned()),
            key: Default::default(),
            source_icon: RefCell::new(None),
            icon: Default::default(),
            fallback: RefCell::new(fallback),
            taskbar: Default::default(),
            progress: Cell::new(None),
            media_controls: RefCell::new(None),
            thumbbar_added: Cell::new(false),
            media_icons: Default::default(),
            media_invoker: Default::default(),
            smtc: RefCell::new(None),
        });
        // SAFETY: the subclass uses thread-local ownership and no raw Rust pointer.
        if !unsafe { SetWindowSubclass(hwnd, Some(proc), SUBCLASS, 0) }.as_bool() {
            return Err(Error::new(
                E_FAIL,
                "Cannot observe the mapped taskbar button",
            ));
        }
        MAPPED.with_borrow_mut(|windows| windows.insert(hwnd.0 as isize, mapped.clone()));
        mapped
    };
    mapped.key.replace(key.map(str::to_owned));
    mapped.media_invoker.replace(invoker);
    let cached_bitmap = key.and_then(|k| KEY_ICONS.with_borrow(|cache| cache.get(k).cloned()));
    if let Some(bitmap) = cached_bitmap
        && let Ok(icon) = Mapped::build_source_icon(hwnd, backend_id, &bitmap)
    {
        mapped.source_icon.replace(Some(bitmap));
        mapped.set_icon(Some(Rc::new(icon)));
    } else {
        mapped.source_icon.replace(None);
        mapped.set_icon(None);
    }
    mapped.progress.set(None);
    mapped.media_controls.replace(None);
    mapped.update_progress()?;
    mapped.update_media_controls()?;
    refresh_unmapped_smtc();
    Ok(())
}

pub(super) fn has_icon(key: &str) -> bool {
    bound(key).is_some_and(|mapped| mapped.source_icon.borrow().is_some())
}

fn bound(key: &str) -> Option<Rc<Mapped>> {
    MAPPED.with_borrow(|windows| {
        windows
            .values()
            .find(|m| m.key.borrow().as_deref() == Some(key))
            .cloned()
    })
}

pub(super) fn attention(key: &str) -> bool {
    let Some(mapped) = bound(key) else {
        return false;
    };
    // SAFETY: mapped belongs to this STA and remains registered through WM_NCDESTROY.
    // The source event carries no duration. Use one native pulse at the system
    // cadence. Its return value is the previous activation state.
    unsafe {
        let foreground = GetForegroundWindow();
        if foreground != mapped.hwnd
            && GetAncestor(foreground, GA_ROOTOWNER) != mapped.hwnd
            && IsWindowVisible(mapped.hwnd).as_bool()
        {
            let _ = FlashWindowEx(&FLASHWINFO {
                cbSize: size_of::<FLASHWINFO>() as u32,
                hwnd: mapped.hwnd,
                dwFlags: FLASHW_TRAY,
                uCount: 1,
                dwTimeout: 0,
            });
        }
    }
    true
}

pub(super) fn apply_media_controls(key: &str, controls: Option<WindowMediaControls>) -> Result<()> {
    let Some(mapped) = bound(key) else {
        return Ok(());
    };
    if *mapped.media_controls.borrow() == controls {
        return Ok(());
    }
    mapped.media_controls.replace(controls);
    mapped.update_media_controls()
}

/// Synchronize the fallback client SMTC proxy for remote media sessions whose
/// source window is not currently mapped to any local HWND (for example in
/// full-desktop mode or while a player is minimized to the remote tray).
pub(super) fn sync_unmapped_media_controls(
    sessions: Vec<(String, WindowMediaControls, MediaInvoker)>,
) {
    LAST_REMOTE_CONTROLS.with_borrow_mut(|slot| *slot = sessions);
    refresh_unmapped_smtc();
}

fn refresh_unmapped_smtc() {
    let selected = LAST_REMOTE_CONTROLS.with_borrow(|sessions| {
        let mut unmapped = sessions.iter().filter(|(key, _, _)| bound(key).is_none());
        let mut fallback = None;
        for (_, ctrl, invoker) in &mut unmapped {
            if ctrl.playing {
                return Some((ctrl.clone(), invoker.clone()));
            }
            if fallback.is_none() {
                fallback = Some((ctrl.clone(), invoker.clone()));
            }
        }
        fallback
    });
    UNMAPPED_SMTC.with_borrow_mut(|slot| {
        if selected.is_some() && slot.is_none() {
            match smtc::FallbackProxy::new() {
                Ok(proxy) => *slot = Some(proxy),
                Err(error) => {
                    diagnostic!("Cannot create fallback SMTC proxy: {error}");
                    return;
                }
            }
        }
        if let Some(proxy) = slot.as_mut()
            && let Err(error) = proxy.sync(selected)
        {
            diagnostic!("Cannot sync fallback SMTC proxy: {error}");
        }
    });
}

pub(super) fn apply(key: &str, asset: &WindowAsset) -> Result<()> {
    match asset {
        WindowAsset::Icon(bitmap) => {
            let valid_bitmap = bitmap.width > 0
                && bitmap.height > 0
                && (bitmap.width as usize)
                    .checked_mul(bitmap.height as usize)
                    .and_then(|n| n.checked_mul(4))
                    == Some(bitmap.rgba.len());
            if valid_bitmap {
                KEY_ICONS.with_borrow_mut(|cache| {
                    if cache.len() >= MAX_CACHED_MAPPED_ICONS && !cache.contains_key(key) {
                        cache.clear();
                    }
                    cache.insert(key.to_owned(), bitmap.clone());
                });
            }
            let Some(mapped) = bound(key) else {
                return Ok(());
            };
            let backend_id = mapped.backend_id.borrow().clone();
            let icon = Mapped::build_source_icon(mapped.hwnd, &backend_id, bitmap)?;
            mapped.source_icon.replace(Some(bitmap.clone()));
            mapped.set_icon(Some(Rc::new(icon)));
        }
        WindowAsset::Unavailable(WindowAssetKind::Icon) => {
            KEY_ICONS.with_borrow_mut(|cache| {
                cache.remove(key);
            });
            let Some(mapped) = bound(key) else {
                return Ok(());
            };
            mapped.source_icon.replace(None);
            mapped.set_icon(None);
        }
        WindowAsset::TaskbarProgress(progress) => {
            let Some(mapped) = bound(key) else {
                return Ok(());
            };
            mapped.progress.set(Some(*progress));
            mapped.update_progress()?;
        }
        WindowAsset::Unavailable(WindowAssetKind::TaskbarProgress) => {
            let Some(mapped) = bound(key) else {
                return Ok(());
            };
            mapped.progress.set(None);
            mapped.update_progress()?;
        }
        _ => {}
    }
    Ok(())
}

unsafe extern "system" fn proc(
    hwnd: HWND,
    msg: u32,
    wp: WPARAM,
    lp: LPARAM,
    id: usize,
    _: usize,
) -> LRESULT {
    let current = MAPPED.with_borrow(|windows| windows.get(&(hwnd.0 as isize)).cloned());
    if let Some(mapped) = &current {
        if msg == mapped.created_message
            && let Err(error) = mapped.button_created()
        {
            diagnostic!("Cannot restore mapped taskbar progress: {error}");
        } else if msg == WM_REFRESH_REMOTE_ICON || msg == WM_DPICHANGED {
            if let Err(error) = mapped.refresh_icon() {
                diagnostic!("Cannot refresh mapped remote icon: {error}");
            }
        } else if msg == WM_COMMAND
            && let Some(action) = thumbbar_action(wp)
            && let Some(invoker) = mapped.media_invoker.borrow().clone()
        {
            invoker(action);
        } else if msg == WM_NCDESTROY {
            mapped.smtc.borrow_mut().take();
            viewer_backends()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&(hwnd.0 as isize));
            // SAFETY: remove this subclass before the HWND can be reused.
            unsafe {
                let _ = RemoveWindowSubclass(hwnd, Some(proc), id);
            }
            MAPPED.with_borrow_mut(|windows| windows.remove(&(hwnd.0 as isize)));
            refresh_unmapped_smtc();
        }
    }
    // SAFETY: forward original arguments. The local Rc retains both HICONs
    // until all remaining window procedures finish WM_NCDESTROY.
    unsafe { DefSubclassProc(hwnd, msg, wp, lp) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyremote_session::{TaskbarValue, WindowBitmap};
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DestroyWindow, ICON_BIG, SendMessageW, WM_GETICON, WS_POPUP,
    };

    #[test]
    fn progress_preserves_exact_fraction_and_clears_unknown_values() {
        let progress = |state, value| Some(TaskbarProgress { state, value });
        assert_eq!(
            progress_value(progress(
                TaskbarState::Paused,
                Some(TaskbarValue {
                    completed: 4,
                    total: u64::MAX
                })
            )),
            (TBPF_PAUSED, Some((4, u64::MAX)))
        );
        assert_eq!(
            progress_value(progress(TaskbarState::Error, None)),
            (TBPF_NOPROGRESS, None)
        );
        assert_eq!(
            progress_value(progress(TaskbarState::Indeterminate, None)),
            (TBPF_INDETERMINATE, None)
        );
        assert_eq!(progress_value(None), (TBPF_NOPROGRESS, None));
    }

    #[test]
    fn hidden_viewer_rebind_discards_previous_window_assets_and_restores_its_icon() {
        let make = || {
            // SAFETY: create a private hidden HWND, without registering a taskbar button.
            unsafe {
                CreateWindowExW(
                    Default::default(),
                    w!("STATIC"),
                    w!("asset fixture"),
                    WS_POPUP,
                    0,
                    0,
                    64,
                    64,
                    None,
                    None,
                    None,
                    None,
                )
            }
            .unwrap()
        };
        let hwnd = make();
        let second = make();
        let icon = || {
            // SAFETY: synchronous read of the test's own HWND on this thread.
            unsafe { SendMessageW(hwnd, WM_GETICON, Some(WPARAM(ICON_BIG as usize)), None) }
        };
        bind(hwnd, "studio", Some("w-1-5-2"), None).unwrap();
        let fallback = icon();
        bind(second, "studio", Some("w-1-5-3"), None).unwrap();
        // SAFETY: this other hidden HWND belongs to the same test thread.
        let second_icon =
            || unsafe { SendMessageW(second, WM_GETICON, Some(WPARAM(ICON_BIG as usize)), None) };
        let second_fallback = second_icon();
        let asset = WindowAsset::Icon(WindowBitmap {
            width: 2,
            height: 2,
            rgba: [5, 10, 20, 255].repeat(4),
        });
        apply("w-1-5-2", &asset).unwrap();
        assert_ne!(icon(), fallback);
        assert_eq!(second_icon(), second_fallback);
        apply("w-1-5-3", &asset).unwrap();
        let second_real = second_icon();
        assert_ne!(second_real, second_fallback);
        let progress = TaskbarProgress {
            state: TaskbarState::Indeterminate,
            value: None,
        };
        apply("w-1-5-3", &WindowAsset::TaskbarProgress(progress)).unwrap();
        MAPPED.with_borrow(|m| {
            assert_eq!(m[&(second.0 as isize)].progress.get(), Some(progress));
            assert_eq!(m[&(hwnd.0 as isize)].progress.get(), None);
        });
        bind(hwnd, "studio", Some("w-1-6-2"), None).unwrap();
        assert_eq!(icon(), fallback);
        apply("w-1-5-2", &asset).unwrap();
        assert_eq!(icon(), fallback);
        apply("w-1-6-2", &asset).unwrap();
        assert_ne!(icon(), fallback);
        apply("w-1-6-2", &WindowAsset::Unavailable(WindowAssetKind::Icon)).unwrap();
        assert_eq!(icon(), fallback);
        bind(hwnd, "studio", None, None).unwrap();
        apply("w-1-6-2", &asset).unwrap();
        assert_eq!(icon(), fallback);
        // SAFETY: this hidden HWND is still live and belongs to this thread.
        unsafe { DestroyWindow(hwnd) }.unwrap();
        assert_eq!(second_icon(), second_real);
        apply("w-1-5-3", &WindowAsset::Unavailable(WindowAssetKind::Icon)).unwrap();
        assert_eq!(second_icon(), second_fallback);
        // SAFETY: this test owns the remaining hidden HWND.
        unsafe { DestroyWindow(second) }.unwrap();
        assert!(MAPPED.with_borrow(|m| m.is_empty()));

        // Re-binding a fresh HWND to a window key whose icon was already
        // fetched (e.g. reopening windows after exiting Full Desktop mode)
        // restores its badged app icon immediately without a fallback flash.
        let reopened = make();
        bind(reopened, "studio", Some("w-1-5-2"), None).unwrap();
        assert!(has_icon("w-1-5-2"));
        // SAFETY: synchronous read & cleanup of the test's own hidden HWND.
        unsafe {
            let reopened_icon =
                SendMessageW(reopened, WM_GETICON, Some(WPARAM(ICON_BIG as usize)), None);
            assert_ne!(reopened_icon, fallback);
            DestroyWindow(reopened).unwrap();
        }
        // Pre-seeding an icon while the window is still unmapped (e.g. fetched
        // for taskbar previews or the Launcher UI) populates `KEY_ICONS` so a
        // subsequent `bind()` starts with the real badged icon immediately.
        let unmapped_asset = WindowAsset::Icon(WindowBitmap {
            width: 2,
            height: 2,
            rgba: [90, 140, 210, 255].repeat(4),
        });
        apply("w-1-9-9", &unmapped_asset).unwrap();
        let newly_mapped = make();
        bind(newly_mapped, "studio", Some("w-1-9-9"), None).unwrap();
        assert!(has_icon("w-1-9-9"));
        // SAFETY: synchronous cleanup of the test's own hidden HWND.
        unsafe {
            let mapped_icon = SendMessageW(
                newly_mapped,
                WM_GETICON,
                Some(WPARAM(ICON_BIG as usize)),
                None,
            );
            assert_ne!(mapped_icon, fallback);
            DestroyWindow(newly_mapped).unwrap();
        }
        KEY_ICONS.with_borrow_mut(HashMap::clear);
    }

    #[test]
    fn thumbbar_flags_and_command_decoding_match_smtc_state() {
        assert_eq!(button_flags(None), [THBF_HIDDEN, THBF_HIDDEN, THBF_HIDDEN]);
        assert_eq!(
            button_flags(Some(&WindowMediaControls {
                window_id: 7,
                playing: true,
                can_previous: false,
                can_play_pause: true,
                can_next: true,
                title: None,
                artist: None,
            })),
            [THBF_DISABLED, THBF_ENABLED, THBF_ENABLED]
        );
        let mk = |notify: u32, id: u32| WPARAM(((notify as usize) << 16) | (id as usize));
        assert_eq!(
            thumbbar_action(mk(THBN_CLICKED, BTN_PREVIOUS)),
            Some(MediaControlAction::Previous)
        );
        assert_eq!(
            thumbbar_action(mk(THBN_CLICKED, BTN_PLAY_PAUSE)),
            Some(MediaControlAction::PlayPause)
        );
        assert_eq!(
            thumbbar_action(mk(THBN_CLICKED, BTN_NEXT)),
            Some(MediaControlAction::Next)
        );
        assert_eq!(thumbbar_action(mk(0, BTN_PLAY_PAUSE)), None);
        assert_eq!(thumbbar_action(mk(THBN_CLICKED, 0x9999)), None);
    }
}
