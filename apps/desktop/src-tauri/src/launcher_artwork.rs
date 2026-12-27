//! DWM asks synchronously. Answer with the last owned image and wake DWM
//! when the first authorized catalog pixels arrive on the launcher's UI thread.
use super::*;
use tauri::{AppHandle, image::Image};
use tokio::sync::Semaphore;

#[derive(Clone)]
pub(super) struct Reader {
    app: AppHandle,
    icons: Arc<Semaphore>,
    captures: Arc<Semaphore>,
}
impl Reader {
    pub(super) fn new(app: AppHandle) -> Self {
        Self {
            app,
            icons: Arc::new(Semaphore::new(3)),
            captures: Arc::new(Semaphore::new(1)),
        }
    }
}

#[derive(Default, Copy, Clone, PartialEq, Eq)]
enum Demand {
    #[default]
    Idle,
    BeforeAdmission,
    Pending,
    Invalidated,
    Known,
}

pub(super) struct RemoteArtwork {
    reader: Reader,
    icon: Cell<Demand>,
    thumb: Cell<Demand>,
    progress: Cell<Demand>,
    icon_image: RefCell<Option<Rc<Image<'static>>>>,
    installed: RefCell<Option<Icon>>,
    thumbnail: RefCell<Option<Rc<Thumbnail>>>,
}

struct Thumbnail {
    image: Image<'static>,
    native: Rc<Bitmap>,
}

impl RemoteArtwork {
    pub(super) fn new(reader: Reader) -> Self {
        Self {
            reader,
            icon: Default::default(),
            thumb: Default::default(),
            progress: Default::default(),
            icon_image: Default::default(),
            installed: Default::default(),
            thumbnail: Default::default(),
        }
    }
    pub(super) fn thumbnail(&self, width: u32, height: u32) -> Result<Option<Rc<Bitmap>>> {
        let Some(cached) = self.thumbnail.borrow().clone() else {
            return Ok(None);
        };
        if cached.image.width() <= width && cached.image.height() <= height {
            return Ok(Some(cached.native.clone()));
        }
        Bitmap::from_thumbnail(&cached.image, width, height).map(|small| Some(Rc::new(small)))
    }
    pub(super) fn icon_image(&self) -> Option<Rc<Image<'static>>> {
        self.icon_image.borrow().clone()
    }

    pub(super) fn refresh_icon_for_dpi(&self, hwnd: HWND) {
        let Some(source) = self.icon_image.borrow().clone() else {
            return;
        };
        let (big_edge, small_edge) = super::window_icon_edges(hwnd);
        let built = (|| {
            let big = icons::resize_lanczos3(&source, big_edge, big_edge)?;
            let small = icons::resize_lanczos3(&source, small_edge, small_edge)?;
            Icon::from_pair(&big, &small).ok()
        })();
        if let Some(icon) = built {
            icon.set_on(hwnd);
            self.installed.replace(Some(icon));
        }
    }

    fn demand(&self, kind: WindowAssetKind) -> Option<&Cell<Demand>> {
        match kind {
            WindowAssetKind::Icon => Some(&self.icon),
            WindowAssetKind::Thumbnail => Some(&self.thumb),
            WindowAssetKind::TaskbarProgress => Some(&self.progress),
        }
    }

    /// Explorer can synchronously ask for artwork while registering the tab.
    /// Only issue the deferred reads once the proxy is clickable and searchable.
    pub(super) fn admitted(&self, target: &Target) {
        for (state, kind) in [
            (&self.icon, WindowAssetKind::Icon),
            (&self.thumb, WindowAssetKind::Thumbnail),
            (&self.progress, WindowAssetKind::TaskbarProgress),
        ] {
            if state.get() == Demand::BeforeAdmission {
                state.set(Demand::Idle);
                self.request(target, kind);
            }
        }
        // Proactively warm proxy tab icons (bounded by the 3-slot icon
        // semaphore) and mirror any active taskbar progress onto the Remote's
        // taskbar anchor before the user hovers the thumbnail strip.
        self.request(target, WindowAssetKind::Icon);
        self.request(target, WindowAssetKind::TaskbarProgress);
    }

    pub(super) fn request(&self, target: &Target, kind: WindowAssetKind) {
        let Some(state) = self.demand(kind) else {
            return;
        };
        if state.get() != Demand::Idle {
            return;
        }
        if !target.alive.load(Ordering::Acquire) {
            state.set(Demand::BeforeAdmission);
            return;
        }
        state.set(Demand::Pending);
        let reader = self.reader.clone();
        let key = target.entry.window_id.clone();
        let alive = target.alive.clone();
        tauri::async_runtime::spawn(async move {
            // A catalog WGC capture is single-flight on the Windows host.
            // Waiting for another thumbnail must leave capacity for cheap icons.
            let available = if kind == WindowAssetKind::Thumbnail {
                &reader.captures
            } else {
                &reader.icons
            };
            let Ok(slot) = available.acquire().await else {
                return;
            };
            if !alive.load(Ordering::Acquire) {
                return;
            }
            let result = reader
                .app
                .state::<Host>()
                .read_remote_asset(&key, kind)
                .await;
            drop(slot);
            let app = reader.app.clone();
            let _ = reader.app.run_on_main_thread(move || {
                if alive.load(Ordering::Acquire)
                    && let Some((_backend_id, proxy, target)) = lookup(&app, &key)
                    && let Some(remote) = &target.remote
                {
                    remote.completed(proxy, &target, kind, result);
                }
            });
        });
    }

    fn changed(&self, hwnd: HWND, target: &Target, kind: WindowAssetKind) {
        let Some(state) = self.demand(kind) else {
            return;
        };
        match state.get() {
            Demand::Pending | Demand::Invalidated => state.set(Demand::Invalidated),
            Demand::Known => {
                state.set(Demand::Idle);
                if matches!(kind, WindowAssetKind::Icon | WindowAssetKind::TaskbarProgress) {
                    self.request(target, kind);
                } else {
                    // Retain the last frame until DWM actually asks again.
                    // SAFETY: the caller looked up this still-live UI-thread proxy.
                    let _ = unsafe { DwmInvalidateIconicBitmaps(hwnd) };
                }
            }
            Demand::Idle if kind == WindowAssetKind::TaskbarProgress => {
                self.request(target, kind);
            }
            Demand::Idle | Demand::BeforeAdmission => {}
        }
    }

    fn completed(
        &self,
        hwnd: HWND,
        target: &Target,
        kind: WindowAssetKind,
        result: std::result::Result<WindowAsset, String>,
    ) {
        let Some(state) = self.demand(kind) else {
            return;
        };
        if state.get() == Demand::Invalidated {
            state.set(Demand::Idle);
            self.request(target, kind);
            return;
        }
        let Ok(asset) = result else {
            // A later DWM request may retry a transient read failure.
            state.set(Demand::Idle);
            return;
        };
        if asset.kind() != kind {
            state.set(Demand::Idle);
            return;
        }
        state.set(Demand::Known);
        let mut invalidate_bitmap = true;
        match asset {
            WindowAsset::Thumbnail(encoded) => {
                let Ok(image) = decode_thumbnail_png(&encoded) else {
                    state.set(Demand::Idle);
                    return;
                };
                let Ok(native) = Bitmap::from_thumbnail(&image, image.width(), image.height())
                else {
                    state.set(Demand::Idle);
                    return;
                };
                // Prepare a reusable native DIB before inviting another Shell callback.
                self.thumbnail.replace(Some(Rc::new(Thumbnail {
                    image,
                    native: Rc::new(native),
                })));
            }
            WindowAsset::Unavailable(WindowAssetKind::Thumbnail) => {
                self.thumbnail.take();
            }
            WindowAsset::Icon(bitmap) => {
                let source = Image::new(&bitmap.rgba, bitmap.width, bitmap.height);
                let (big_edge, small_edge) = super::window_icon_edges(hwnd);
                let built = (|| {
                    let big = icons::resize_lanczos3(&source, big_edge, big_edge)?;
                    let small = icons::resize_lanczos3(&source, small_edge, small_edge)?;
                    Icon::from_pair(&big, &small).ok()
                })();
                let Some(icon) = built.or_else(|| {
                    Icon::from_rgba(bitmap.width, bitmap.height, &bitmap.rgba).ok()
                }) else {
                    state.set(Demand::Idle);
                    return;
                };
                icon.set_on(hwnd);
                self.installed.replace(Some(icon));
                self.icon_image.replace(Some(Rc::new(Image::new_owned(
                    bitmap.rgba,
                    bitmap.width,
                    bitmap.height,
                ))));
                // If Explorer has not yet requested a preview bitmap, updating
                // WM_SETICON is sufficient without triggering a DWM invalidation
                // storm across newly registered tabs.
                invalidate_bitmap = target.preview_requested.get();
            }
            WindowAsset::Unavailable(WindowAssetKind::Icon) => {
                target.icon.set_on(hwnd);
                self.installed.take();
                self.icon_image.take();
                invalidate_bitmap = target.preview_requested.get();
            }
            WindowAsset::TaskbarProgress(progress) => {
                let changed = super::set_window_progress(
                    &target.backend_id,
                    &target.entry.window_id,
                    Some(progress),
                );
                invalidate_bitmap = changed && target.preview_requested.get();
            }
            WindowAsset::Unavailable(WindowAssetKind::TaskbarProgress) => {
                let changed = super::set_window_progress(
                    &target.backend_id,
                    &target.entry.window_id,
                    None,
                );
                invalidate_bitmap = changed && target.preview_requested.get();
            }
        }
        if invalidate_bitmap {
            // SAFETY: the current UI-thread group still owns this proxy HWND.
            if let Err(error) = unsafe { DwmInvalidateIconicBitmaps(hwnd) } {
                diagnostic!("Cannot refresh taskbar thumbnail: {error}");
            }
        }
    }
}

pub(super) fn decode_thumbnail_png(
    encoded: &anyremote_session::WindowPng,
) -> std::result::Result<Image<'static>, ()> {
    if !(1..=anyremote_session::MAX_THUMBNAIL_WIDTH).contains(&encoded.width)
        || !(1..=anyremote_session::MAX_THUMBNAIL_HEIGHT).contains(&encoded.height)
    {
        return Err(());
    }
    let mut decoder = png::Decoder::new_with_limits(
        std::io::Cursor::new(&encoded.png),
        png::Limits {
            bytes: 4 * 1024 * 1024,
        },
    );
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info().map_err(|_| ())?;
    let output_len = reader.output_buffer_size().ok_or(())?;
    if output_len > 4 * 1024 * 1024 {
        return Err(());
    }
    let mut buf = vec![0u8; output_len];
    let info = reader.next_frame(&mut buf).map_err(|_| ())?;
    if info.width != encoded.width || info.height != encoded.height {
        return Err(());
    }
    let pixels = &buf[..info.buffer_size()];
    let rgba = match info.color_type {
        png::ColorType::Rgba => pixels.to_vec(),
        png::ColorType::Rgb => {
            let mut out = Vec::with_capacity(info.width as usize * info.height as usize * 4);
            for rgb in pixels.chunks_exact(3) {
                out.extend_from_slice(&[rgb[0], rgb[1], rgb[2], 255]);
            }
            out
        }
        _ => return Err(()),
    };
    Ok(Image::new_owned(rgba, info.width, info.height))
}

pub(super) fn lookup(_app: &AppHandle, key: &str) -> Option<(String, HWND, Rc<Target>)> {
    for (backend_id, parent) in super::live_anchor_hwnds() {
        let mut data = 0;
        // SAFETY: only called by run_on_main_thread. Each live anchor owns its
        // subclass's Box<Rc<Group>>. No native call occurs while borrowing it.
        let group = unsafe {
            if !GetWindowSubclass(parent, Some(parent_proc), SUBCLASS_ID, Some(&mut data))
                .as_bool()
            {
                continue;
            }
            Rc::clone(&*(data as *const Rc<Group>))
        };
        if !group.alive.load(Ordering::Acquire) {
            continue;
        }
        let proxies = group.proxies.borrow();
        if let Some(proxy) = proxies.iter().find(|p| p.target.entry.window_id == key) {
            return Some((backend_id, proxy.hwnd.get(), proxy.target.clone()));
        }
    }
    None
}

pub(in crate::shell) fn invalidate(app: &AppHandle, key: String, kind: WindowAssetKind) {
    let handle = app.clone();
    let _ = app.run_on_main_thread(move || {
        if let Some((_backend_id, hwnd, target)) = lookup(&handle, &key)
            && let Some(remote) = &target.remote
        {
            remote.changed(hwnd, &target, kind);
        }
    });
}
