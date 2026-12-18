//! Explorer file drops are a local gesture to offer files to the remote clipboard.
//! The destination is the selected, authorized APP attachment at the time of the drop.
use super::{EmbeddedDirectory, Observer, WindowRole};
use std::{
    cell::{Cell, RefCell},
    collections::BTreeMap,
    ffi::OsString,
    os::windows::ffi::OsStringExt,
    path::PathBuf,
    rc::Rc,
    sync::{Arc, Weak},
};
use windows::Win32::{
    Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM},
    Graphics::Gdi::ClientToScreen,
    UI::{
        Shell::{
            DefSubclassProc, DragAcceptFiles, DragFinish, DragQueryFileW, DragQueryPoint, HDROP,
            RemoveWindowSubclass, SetWindowSubclass,
        },
        WindowsAndMessaging::{GW_CHILD, GetWindow, WM_DROPFILES, WM_NCDESTROY},
    },
};

mod prompt;
use prompt::Prompt;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Key {
    pub session: u64,
    pub connection: u64,
    pub window: u64,
}

#[derive(Clone)]
pub(super) struct Grant {
    pub key: Key,
    attachment: u64,
    title: String,
}
impl Grant {
    pub(super) fn from_directory(directory: &EmbeddedDirectory) -> Option<Self> {
        if !directory.connected || !directory.remote_allowed {
            return None;
        }
        let attachment = directory.exchange_attachment?;
        let window = directory.mapped_window?;
        let key = Key {
            session: directory.session_id?,
            connection: directory.connection_id?,
            window,
        };
        if directory.selected_attachment != Some(attachment)
            || !directory.attachments.iter().any(|a| {
                a.id == attachment
                    && a.connection_id == key.connection
                    && a.target.window_id() == Some(window)
            })
        {
            return None;
        }
        let info = directory.windows.iter().find(|info| {
            info.window_id == window
                && info.role == WindowRole::Independent
                && (info.visible || info.minimized)
        })?;
        Some(Self {
            key,
            attachment,
            title: if info.title.is_empty() {
                format!("Windows 进程 {}", info.process_id)
            } else {
                info.title.clone()
            },
        })
    }
    fn same(&self, other: &Self) -> bool {
        self.key == other.key && self.attachment == other.attachment
    }
}

#[derive(Default)]
pub(super) struct State {
    grant: Option<Grant>,
    pending: Option<Arc<Prompt>>,
}
impl State {
    pub(super) fn update(&mut self, grant: Option<Grant>) -> bool {
        let changed = self.grant.as_ref().map(|g| g.key) != grant.as_ref().map(|g| g.key);
        if let Some(pending) = &self.pending
            && !grant.as_ref().is_some_and(|g| g.same(&pending.grant))
        {
            pending.close();
            self.pending = None;
        }
        self.grant = grant;
        changed
    }
    fn retire(&mut self, owner: isize) {
        if let Some(pending) = self.pending.take_if(|p| p.owner == owner) {
            pending.close();
        }
    }
    fn begin(
        &mut self,
        owner: isize,
        key: Key,
        drop_client_point: Option<[i32; 2]>,
    ) -> Option<Arc<Prompt>> {
        let grant = self.grant.as_ref().filter(|g| g.key == key)?;
        if self.pending.is_some() {
            return None;
        }
        let pending = Arc::new(Prompt::new(owner, grant.clone(), drop_client_point));
        self.pending = Some(pending.clone());
        Some(pending)
    }
    fn owns(&self, pending: &Arc<Prompt>) -> bool {
        self.grant.as_ref().is_some_and(|g| g.same(&pending.grant))
            && self
                .pending
                .as_ref()
                .is_some_and(|p| Arc::ptr_eq(p, pending))
    }
}

#[cfg(test)]
mod tests;

struct Route {
    owner: isize,
    key: Key,
    observer: Weak<Observer>,
    enabled: Cell<bool>,
}
const SUBCLASS: usize = 0x4157;
thread_local! {
    static ROUTES: RefCell<BTreeMap<isize,Rc<Route>>> = const {RefCell::new(BTreeMap::new())};
}

fn accept(hwnd: isize, route: &Route, selected: Option<Key>) {
    let enable = Some(route.key) == selected;
    if route.enabled.replace(enable) != enable {
        // SAFETY: the subclass ties this handle to the current viewer STA.
        unsafe { DragAcceptFiles(HWND(hwnd as *mut _), enable) }
    }
}
pub(super) fn refresh(selected: Option<Key>) {
    let routes: Vec<_> =
        ROUTES.with_borrow(|all| all.iter().map(|(hwnd, r)| (*hwnd, r.clone())).collect());
    for (hwnd, route) in routes {
        accept(hwnd, &route, selected);
    }
}
pub(super) fn bind(owner: isize, key: Option<Key>, observer: &Arc<Observer>) {
    let root = HWND(owner as *mut _);
    // SAFETY: Presenting supplies the live, STA-owned root of a mapped viewer.
    // Its video surface is its sole child. A drop can land on either client area.
    let surface = unsafe { GetWindow(root, GW_CHILD) }.ok();
    let selected = observer
        .observed
        .lock()
        .unwrap()
        .file_drop
        .grant
        .as_ref()
        .map(|g| g.key);
    for hwnd in [Some(root), surface].into_iter().flatten() {
        let id = hwnd.0 as isize;
        let old = ROUTES.with_borrow(|all| all.get(&id).cloned());
        if old.as_ref().map(|r| r.key) == key {
            continue;
        }
        if let Some(old) = old {
            accept(id, &old, None);
            if id == owner {
                observer.observed.lock().unwrap().file_drop.retire(owner);
            }
            // SAFETY: detach only this adapter's subclass before replacing its routing.
            unsafe {
                let _ = RemoveWindowSubclass(hwnd, Some(proc), SUBCLASS);
            }
            ROUTES.with_borrow_mut(|all| all.remove(&id));
        }
        let Some(key) = key else {
            continue;
        };
        // SAFETY: invoked synchronously by this HWND's owner, with no native pointers in data.
        if !unsafe { SetWindowSubclass(hwnd, Some(proc), SUBCLASS, 0) }.as_bool() {
            diagnostic!("Cannot install the mapped file drop receiver");
            continue;
        }
        let route = Rc::new(Route {
            owner,
            key,
            observer: Arc::downgrade(observer),
            enabled: Cell::new(false),
        });
        ROUTES.with_borrow_mut(|all| all.insert(id, route.clone()));
        accept(id, &route, selected);
    }
}

struct Files(HDROP);
impl Drop for Files {
    fn drop(&mut self) {
        // SAFETY: WM_DROPFILES transfers this HDROP to the receiving HWND.
        unsafe { DragFinish(self.0) }
    }
}
impl Files {
    fn drop_client_point(&self, hwnd: HWND, expected_attachment: u64) -> Option<[i32; 2]> {
        let mut pt = POINT::default();
        // SAFETY: DragQueryPoint and ClientToScreen read coordinates from the live HDROP and viewer HWND.
        unsafe {
            if !DragQueryPoint(self.0, &mut pt).as_bool()
                || !ClientToScreen(hwnd, &mut pt).as_bool()
            {
                return None;
            }
        }
        let (attachment, client_pt) =
            anyremote_debug_client::mapped_window_client_point(hwnd.0 as isize, [pt.x, pt.y])?;
        (attachment == expected_attachment).then_some(client_pt)
    }

    fn paths(&self) -> Result<Vec<PathBuf>, &'static str> {
        // SAFETY: each call uses the same owned HDROP. Lengths are checked
        // before allocation and the destination always includes its terminator.
        unsafe {
            let count = DragQueryFileW(self.0, u32::MAX, None) as usize;
            if !(1..=anyremote_session::exchange::MAX_FILES).contains(&count) {
                return Err("一次可发送 1 至 256 个本地文件或文件夹。");
            }
            let mut files = Vec::with_capacity(count);
            for i in 0..count as u32 {
                let len = DragQueryFileW(self.0, i, None) as usize;
                if !(1..=32767).contains(&len) {
                    return Err("无法读取拖入的文件。");
                }
                let mut wide = vec![0; len + 1];
                if DragQueryFileW(self.0, i, Some(&mut wide)) as usize != len {
                    return Err("无法读取拖入的文件。");
                }
                files.push(PathBuf::from(OsString::from_wide(&wide[..len])));
            }
            Ok(files)
        }
    }
}

unsafe extern "system" fn proc(
    hwnd: HWND,
    msg: u32,
    word: WPARAM,
    long: LPARAM,
    id: usize,
    _: usize,
) -> LRESULT {
    let key = hwnd.0 as isize;
    if msg == WM_DROPFILES {
        let files = Files(HDROP(word.0 as *mut _));
        let route = ROUTES.with_borrow(|all| all.get(&key).cloned());
        if let Some(route) = route
            && route.enabled.get()
            && let Some(observer) = route.observer.upgrade()
        {
            let expected_attachment = observer
                .observed
                .lock()
                .unwrap()
                .file_drop
                .grant
                .as_ref()
                .filter(|g| g.key == route.key)
                .map(|g| g.attachment);
            let drop_client_point =
                expected_attachment.and_then(|att| files.drop_client_point(hwnd, att));
            let pending = observer.observed.lock().unwrap().file_drop.begin(
                route.owner,
                route.key,
                drop_client_point,
            );
            if let Some(pending) = pending {
                prompt::start(observer, pending, files.paths());
            }
        }
        return LRESULT(0);
    }
    if msg == WM_NCDESTROY {
        let route = ROUTES.with_borrow_mut(|all| all.remove(&key));
        if let Some(route) = route
            && key == route.owner
            && let Some(observer) = route.observer.upgrade()
        {
            observer.observed.lock().unwrap().file_drop.retire(key);
        }
        // SAFETY: release only this window's subclass, on its own thread.
        unsafe {
            let _ = RemoveWindowSubclass(hwnd, Some(proc), id);
        }
    }
    // SAFETY: continue the same window's message chain.
    unsafe { DefSubclassProc(hwnd, msg, word, long) }
}
