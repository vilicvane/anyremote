//! DWM asks synchronously. Answer immediately with the last cached image (if
//! any) and refresh in the background on the launcher's UI thread.
use super::*;
use std::{
    collections::hash_map::DefaultHasher,
    hash::{Hash, Hasher},
    time::{Duration, Instant},
};
use tauri::{AppHandle, image::Image};
use tokio::sync::Semaphore;

const MAX_CACHED_WINDOWS: usize = 128;
const THUMBNAIL_FRESHNESS: Duration = Duration::from_secs(3);
const THUMBNAIL_RETRY_COOLDOWN: Duration = Duration::from_secs(2);
const ICON_RETRY_COOLDOWN: Duration = Duration::from_secs(2);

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

pub(super) struct Thumbnail {
    image: Image<'static>,
    native: Rc<Bitmap>,
    png_len: usize,
    png_hash: u64,
    captured_at: Instant,
}

impl Thumbnail {
    pub(super) fn size(&self) -> (u32, u32) {
        (self.image.width(), self.image.height())
    }

    fn same_content(&self, other: &Self) -> bool {
        self.png_len == other.png_len
            && self.png_hash == other.png_hash
            && self.image.width() == other.image.width()
            && self.image.height() == other.image.height()
    }
}

#[derive(Clone)]
struct CachedArtwork {
    icon: Option<Rc<Image<'static>>>,
    thumbnail: Option<Rc<Thumbnail>>,
    last_aspect: Option<(u32, u32)>,
    last_used: Instant,
}

#[derive(Default)]
struct ArtworkCache {
    entries: HashMap<String, CachedArtwork>,
}

impl ArtworkCache {
    fn get(&mut self, key: &str) -> Option<CachedArtwork> {
        let entry = self.entries.get_mut(key)?;
        entry.last_used = Instant::now();
        Some(entry.clone())
    }

    fn put_icon(&mut self, key: String, icon: Option<Rc<Image<'static>>>) {
        let now = Instant::now();
        if let Some(entry) = self.entries.get_mut(&key) {
            entry.icon = icon;
            entry.last_used = now;
        } else if icon.is_some() {
            self.evict_if_full();
            self.entries.insert(
                key,
                CachedArtwork {
                    icon,
                    thumbnail: None,
                    last_aspect: None,
                    last_used: now,
                },
            );
        }
    }

    fn put_thumbnail(&mut self, key: String, thumbnail: Rc<Thumbnail>) {
        let now = Instant::now();
        let aspect = thumbnail.size();
        if let Some(entry) = self.entries.get_mut(&key) {
            entry.thumbnail = Some(thumbnail);
            entry.last_aspect = Some(aspect);
            entry.last_used = now;
        } else {
            self.evict_if_full();
            self.entries.insert(
                key,
                CachedArtwork {
                    icon: None,
                    thumbnail: Some(thumbnail),
                    last_aspect: Some(aspect),
                    last_used: now,
                },
            );
        }
    }

    fn put_aspect(&mut self, key: String, aspect: (u32, u32)) {
        if aspect.0 == 0 || aspect.1 == 0 {
            return;
        }
        let now = Instant::now();
        if let Some(entry) = self.entries.get_mut(&key) {
            entry.last_aspect = Some(aspect);
            entry.last_used = now;
        } else {
            self.evict_if_full();
            self.entries.insert(
                key,
                CachedArtwork {
                    icon: None,
                    thumbnail: None,
                    last_aspect: Some(aspect),
                    last_used: now,
                },
            );
        }
    }

    fn prune(&mut self, live_keys: &HashSet<&str>) {
        self.entries
            .retain(|key, _| live_keys.contains(key.as_str()));
    }

    fn clear(&mut self) {
        self.entries.clear();
    }

    fn evict_if_full(&mut self) {
        while self.entries.len() >= MAX_CACHED_WINDOWS {
            let Some(oldest) = self
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.last_used)
                .map(|(key, _)| key.clone())
            else {
                break;
            };
            self.entries.remove(&oldest);
        }
    }
}

thread_local! {
    static ARTWORK_CACHE: RefCell<ArtworkCache> = RefCell::new(ArtworkCache::default());
}

pub(super) fn remember_aspect(key: &str, aspect: (u32, u32)) {
    ARTWORK_CACHE.with_borrow_mut(|cache| cache.put_aspect(key.to_owned(), aspect));
}

pub(super) fn cached_thumbnail_aspect(key: &str) -> Option<(u32, u32)> {
    ARTWORK_CACHE.with_borrow_mut(|cache| {
        cache.get(key).and_then(|entry| {
            entry
                .thumbnail
                .map(|thumb| thumb.size())
                .or(entry.last_aspect)
        })
    })
}

pub(super) fn prune_cache(live_keys: &HashSet<&str>) {
    ARTWORK_CACHE.with_borrow_mut(|cache| cache.prune(live_keys));
}

pub(super) fn clear_cache() {
    ARTWORK_CACHE.with_borrow_mut(ArtworkCache::clear);
}

fn hash_bytes(bytes: &[u8]) -> u64 {
    let mut hasher = DefaultHasher::new();
    bytes.hash(&mut hasher);
    hasher.finish()
}

fn build_thumbnail(encoded: &anyremote_session::WindowPng, now: Instant) -> Option<Rc<Thumbnail>> {
    let image = decode_thumbnail_png(encoded).ok()?;
    let native = Bitmap::from_thumbnail(&image, image.width(), image.height()).ok()?;
    Some(Rc::new(Thumbnail {
        image,
        native: Rc::new(native),
        png_len: encoded.png.len(),
        png_hash: hash_bytes(&encoded.png),
        captured_at: now,
    }))
}

fn should_refresh_thumbnail(
    state: Demand,
    cached_at: Option<Instant>,
    last_failure: Option<Instant>,
    now: Instant,
) -> bool {
    if matches!(state, Demand::Pending | Demand::Invalidated) {
        return false;
    }
    if let Some(captured_at) = cached_at
        && now.saturating_duration_since(captured_at) < THUMBNAIL_FRESHNESS
    {
        return false;
    }
    if let Some(failed_at) = last_failure
        && now.saturating_duration_since(failed_at) < THUMBNAIL_RETRY_COOLDOWN
    {
        return false;
    }
    true
}

fn should_request_icon(state: Demand, last_failure: Option<Instant>, now: Instant) -> bool {
    if state != Demand::Idle {
        return false;
    }
    if let Some(failed_at) = last_failure
        && now.saturating_duration_since(failed_at) < ICON_RETRY_COOLDOWN
    {
        return false;
    }
    true
}

fn should_notify_dwm_thumbnail(unchanged: bool, delivered_thumbnail: bool) -> bool {
    !unchanged || !delivered_thumbnail
}

pub(super) struct RemoteArtwork {
    reader: Reader,
    icon: Cell<Demand>,
    thumb: Cell<Demand>,
    progress: Cell<Demand>,
    delivered_thumbnail: Cell<bool>,
    last_thumb_failure: Cell<Option<Instant>>,
    last_icon_failure: Cell<Option<Instant>>,
    icon_image: RefCell<Option<Rc<Image<'static>>>>,
    installed: RefCell<Option<Icon>>,
    thumbnail: RefCell<Option<Rc<Thumbnail>>>,
}

impl RemoteArtwork {
    pub(super) fn new(reader: Reader) -> Self {
        Self {
            reader,
            icon: Default::default(),
            thumb: Default::default(),
            progress: Default::default(),
            delivered_thumbnail: Cell::new(false),
            last_thumb_failure: Cell::new(None),
            last_icon_failure: Cell::new(None),
            icon_image: Default::default(),
            installed: Default::default(),
            thumbnail: Default::default(),
        }
    }

    pub(super) fn has_thumbnail(&self) -> bool {
        self.thumbnail.borrow().is_some()
    }

    pub(super) fn has_icon(&self) -> bool {
        self.installed.borrow().is_some()
    }

    pub(super) fn reapply_installed_icon(&self, hwnd: HWND) {
        if let Some(icon) = self.installed.borrow().as_ref() {
            icon.reapply_on(hwnd);
        }
    }

    pub(super) fn mark_thumbnail_delivered(&self) {
        self.delivered_thumbnail.set(true);
    }

    pub(super) fn clear_thumbnail_delivered(&self) {
        self.delivered_thumbnail.set(false);
    }

    /// Synchronously seeds this newly created proxy from the UI-thread artwork
    /// cache before `RegisterTab` so rebuilding a `Group` never flashes blank
    /// icons or drops previously captured thumbnails.
    pub(super) fn seed_from_cache(&self, hwnd: HWND, window_id: &str) {
        let Some(cached) = ARTWORK_CACHE.with_borrow_mut(|cache| cache.get(window_id)) else {
            return;
        };
        if let Some(icon_img) = cached.icon {
            self.install_icon_image(hwnd, icon_img);
            self.icon.set(Demand::Known);
        }
        if let Some(thumb) = cached.thumbnail {
            self.thumbnail.replace(Some(thumb));
            self.thumb.set(Demand::Known);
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

    pub(super) fn thumbnail_aspect(&self) -> Option<(u32, u32)> {
        self.thumbnail.borrow().as_ref().map(|thumb| thumb.size())
    }

    pub(super) fn icon_image(&self) -> Option<Rc<Image<'static>>> {
        self.icon_image.borrow().clone()
    }

    fn install_icon_image(&self, hwnd: HWND, source: Rc<Image<'static>>) -> bool {
        let (big_edge, small_edge) = super::window_icon_edges(hwnd);
        let built = (|| {
            let big = icons::resize_lanczos3(&source, big_edge, big_edge)?;
            let small = icons::resize_lanczos3(&source, small_edge, small_edge)?;
            Icon::from_pair(&big, &small).ok()
        })()
        .or_else(|| Icon::from_rgba(source.width(), source.height(), source.rgba()).ok());
        let Some(icon) = built else {
            return false;
        };
        icon.set_on(hwnd);
        self.installed.replace(Some(icon));
        self.icon_image.replace(Some(source));
        true
    }

    pub(super) fn refresh_icon_for_dpi(&self, hwnd: HWND) {
        let Some(source) = self.icon_image.borrow().clone() else {
            return;
        };
        let _ = self.install_icon_image(hwnd, source);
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

    /// Cache-first stale-while-revalidate thumbnail refresh on taskbar hover:
    /// the caller has already rendered the cached thumbnail (if any), and this
    /// schedules a background capture whenever the cache is missing or older
    /// than `THUMBNAIL_FRESHNESS`.
    pub(super) fn request_thumbnail_for_hover(&self, target: &Target) {
        let now = Instant::now();
        let cached_at = self.thumbnail.borrow().as_ref().map(|t| t.captured_at);
        if !should_refresh_thumbnail(
            self.thumb.get(),
            cached_at,
            self.last_thumb_failure.get(),
            now,
        ) {
            return;
        }
        self.thumb.set(Demand::Idle);
        self.request(target, WindowAssetKind::Thumbnail);
    }

    pub(super) fn request(&self, target: &Target, kind: WindowAssetKind) {
        let Some(state) = self.demand(kind) else {
            return;
        };
        if kind == WindowAssetKind::Icon {
            if !should_request_icon(state.get(), self.last_icon_failure.get(), Instant::now()) {
                return;
            }
        } else if state.get() != Demand::Idle {
            return;
        }
        if !target.alive.load(Ordering::Acquire) {
            state.set(Demand::BeforeAdmission);
            return;
        }
        state.set(Demand::Pending);
        let reader = self.reader.clone();
        let key = target.window_id.clone();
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
                // Always persist completed icons/thumbnails into the shared UI
                // cache even if the originating proxy was replaced by a Group
                // rebuild mid-flight, then apply to whichever proxy is live now.
                let prepared = prepare_cached_asset(&key, &result);
                if let Some((_backend_id, proxy, target)) = lookup(&app, &key)
                    && let Some(remote) = &target.remote
                {
                    remote.completed(proxy, &target, kind, result, prepared);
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
                if matches!(
                    kind,
                    WindowAssetKind::Icon | WindowAssetKind::TaskbarProgress
                ) {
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

    fn apply_prepared_thumbnail(&self, hwnd: HWND, thumb: Rc<Thumbnail>, notify_dwm: bool) {
        let unchanged = self
            .thumbnail
            .borrow()
            .as_ref()
            .is_some_and(|prev| prev.same_content(&thumb));
        let (tw, th) = thumb.size();
        self.thumbnail.replace(Some(thumb));
        self.last_thumb_failure.set(None);
        self.thumb.set(Demand::Known);
        let needs_dwm = should_notify_dwm_thumbnail(unchanged, self.delivered_thumbnail.get());
        if needs_dwm {
            super::sync_proxy_aspect_size(hwnd, Some((tw, th)));
        }
        if notify_dwm && needs_dwm {
            // SAFETY: the current UI-thread group still owns this proxy HWND.
            if let Err(error) = unsafe { DwmInvalidateIconicBitmaps(hwnd) } {
                diagnostic!("Cannot refresh taskbar thumbnail: {error}");
            }
        }
    }

    fn completed(
        &self,
        hwnd: HWND,
        target: &Target,
        kind: WindowAssetKind,
        result: std::result::Result<WindowAsset, String>,
        prepared: Option<PreparedAsset>,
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
            if kind == WindowAssetKind::Thumbnail {
                self.last_thumb_failure.set(Some(Instant::now()));
            } else if kind == WindowAssetKind::Icon {
                self.last_icon_failure.set(Some(Instant::now()));
            }
            // A later DWM request may retry a transient read failure while
            // keeping any previously cached artwork intact.
            state.set(Demand::Idle);
            return;
        };
        if asset.kind() != kind {
            state.set(Demand::Idle);
            return;
        }
        let invalidate_bitmap = match asset {
            WindowAsset::Thumbnail(_) => {
                let Some(PreparedAsset::Thumbnail(thumb)) = prepared else {
                    self.last_thumb_failure.set(Some(Instant::now()));
                    state.set(Demand::Idle);
                    return;
                };
                self.apply_prepared_thumbnail(hwnd, thumb, true);
                return;
            }
            WindowAsset::Unavailable(WindowAssetKind::Thumbnail) => {
                // Keep any previously cached thumbnail (e.g., when a window is
                // minimized or momentarily unavailable) and retry after cooldown
                // instead of permanently latching Demand::Known with a blank tab.
                self.last_thumb_failure.set(Some(Instant::now()));
                state.set(Demand::Idle);
                return;
            }
            WindowAsset::Icon(_) => {
                let Some(PreparedAsset::Icon(source)) = prepared else {
                    self.last_icon_failure.set(Some(Instant::now()));
                    state.set(Demand::Idle);
                    return;
                };
                if !self.install_icon_image(hwnd, source) {
                    self.last_icon_failure.set(Some(Instant::now()));
                    state.set(Demand::Idle);
                    return;
                }
                self.last_icon_failure.set(None);
                state.set(Demand::Known);
                // If Explorer has not yet requested a preview bitmap, updating
                // WM_SETICON is sufficient without triggering a DWM invalidation
                // storm across newly registered tabs.
                target.preview_requested.get() && self.thumbnail.borrow().is_none()
            }
            WindowAsset::Unavailable(WindowAssetKind::Icon) => {
                // Keep any previously known icon across transient mode switches
                // and allow hover/WM_GETICON retries after a short cooldown.
                self.last_icon_failure.set(Some(Instant::now()));
                if self.installed.borrow().is_none() {
                    target.icon.set_on(hwnd);
                }
                state.set(Demand::Idle);
                target.preview_requested.get() && self.thumbnail.borrow().is_none()
            }
            WindowAsset::TaskbarProgress(progress) => {
                state.set(Demand::Known);
                let _ = super::set_window_progress(
                    &target.backend_id,
                    &target.window_id,
                    Some(hwnd),
                    Some(progress),
                );
                false
            }
            WindowAsset::Unavailable(WindowAssetKind::TaskbarProgress) => {
                state.set(Demand::Known);
                let _ = super::set_window_progress(
                    &target.backend_id,
                    &target.window_id,
                    Some(hwnd),
                    None,
                );
                false
            }
        };
        if invalidate_bitmap {
            // SAFETY: the current UI-thread group still owns this proxy HWND.
            if let Err(error) = unsafe { DwmInvalidateIconicBitmaps(hwnd) } {
                diagnostic!("Cannot refresh taskbar thumbnail: {error}");
            }
        }
    }
}

enum PreparedAsset {
    Thumbnail(Rc<Thumbnail>),
    Icon(Rc<Image<'static>>),
}

fn prepare_cached_asset(
    key: &str,
    result: &std::result::Result<WindowAsset, String>,
) -> Option<PreparedAsset> {
    match result {
        Ok(WindowAsset::Thumbnail(encoded)) => {
            let thumb = build_thumbnail(encoded, Instant::now())?;
            ARTWORK_CACHE
                .with_borrow_mut(|cache| cache.put_thumbnail(key.to_owned(), thumb.clone()));
            Some(PreparedAsset::Thumbnail(thumb))
        }
        Ok(WindowAsset::Icon(bitmap)) => {
            let expected = (bitmap.width as usize)
                .checked_mul(bitmap.height as usize)
                .and_then(|n| n.checked_mul(4))?;
            if bitmap.width == 0 || bitmap.height == 0 || bitmap.rgba.len() != expected {
                return None;
            }
            let image = Rc::new(Image::new_owned(
                bitmap.rgba.clone(),
                bitmap.width,
                bitmap.height,
            ));
            ARTWORK_CACHE
                .with_borrow_mut(|cache| cache.put_icon(key.to_owned(), Some(image.clone())));
            Some(PreparedAsset::Icon(image))
        }
        _ => None,
    }
}

/// Seeds the taskbar preview cache whenever the Launcher UI fetches a remote
/// window's thumbnail or icon so subsequent taskbar hovers display immediately.
pub(in crate::shell) fn seed_asset(app: &AppHandle, key: String, asset: WindowAsset) {
    let handle = app.clone();
    let _ = app.run_on_main_thread(move || {
        let prepared = prepare_cached_asset(&key, &Ok(asset));
        let Some((_backend_id, hwnd, target)) = lookup(&handle, &key) else {
            return;
        };
        let Some(remote) = &target.remote else {
            return;
        };
        match prepared {
            Some(PreparedAsset::Thumbnail(thumb)) => {
                remote.apply_prepared_thumbnail(hwnd, thumb, true);
            }
            Some(PreparedAsset::Icon(image)) => {
                if remote.install_icon_image(hwnd, image) {
                    remote.icon.set(Demand::Known);
                    if target.preview_requested.get() && remote.thumbnail.borrow().is_none() {
                        // SAFETY: hwnd is a live UI-thread proxy looked up above.
                        let _ = unsafe { DwmInvalidateIconicBitmaps(hwnd) };
                    }
                }
            }
            None => {}
        }
    });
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
            for rgb in pixels.as_chunks::<3>().0 {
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
            if !GetWindowSubclass(parent, Some(parent_proc), SUBCLASS_ID, Some(&mut data)).as_bool()
            {
                continue;
            }
            Rc::clone(&*(data as *const Rc<Group>))
        };
        if !group.alive.load(Ordering::Acquire) {
            continue;
        }
        let proxies = group.proxies.borrow();
        if let Some(proxy) = proxies.iter().find(|p| p.target.window_id == key) {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stale_while_revalidate_honors_freshness_and_retry_cooldown() {
        let t0 = Instant::now();
        // Missing cache refreshes immediately when idle.
        assert!(should_refresh_thumbnail(Demand::Idle, None, None, t0));
        // Pending captures never duplicate.
        assert!(!should_refresh_thumbnail(Demand::Pending, None, None, t0));
        assert!(!should_refresh_thumbnail(
            Demand::Invalidated,
            None,
            None,
            t0
        ));
        // Fresh cache within THUMBNAIL_FRESHNESS skips re-capture.
        assert!(!should_refresh_thumbnail(
            Demand::Known,
            Some(t0),
            None,
            t0 + Duration::from_secs(1)
        ));
        // Stale cache triggers background refresh while keeping cached pixels.
        assert!(should_refresh_thumbnail(
            Demand::Known,
            Some(t0),
            None,
            t0 + THUMBNAIL_FRESHNESS + Duration::from_millis(1)
        ));
        // Transient failures back off for THUMBNAIL_RETRY_COOLDOWN then retry.
        assert!(!should_refresh_thumbnail(
            Demand::Idle,
            None,
            Some(t0),
            t0 + Duration::from_millis(500)
        ));
        assert!(should_refresh_thumbnail(
            Demand::Idle,
            None,
            Some(t0),
            t0 + THUMBNAIL_RETRY_COOLDOWN + Duration::from_millis(1)
        ));
    }

    #[test]
    fn artwork_cache_preserves_last_non_minimized_aspect() {
        let mut cache = ArtworkCache::default();
        cache.put_aspect("win-1".into(), (1920, 1080));
        assert_eq!(cache.get("win-1").unwrap().last_aspect, Some((1920, 1080)));
        cache.put_aspect("win-1".into(), (0, 100));
        assert_eq!(cache.get("win-1").unwrap().last_aspect, Some((1920, 1080)));
    }

    #[test]
    fn dwm_thumbnail_notification_still_fires_until_real_thumbnail_is_delivered() {
        assert!(should_notify_dwm_thumbnail(true, false));
        assert!(should_notify_dwm_thumbnail(false, false));
        assert!(should_notify_dwm_thumbnail(false, true));
        assert!(!should_notify_dwm_thumbnail(true, true));
    }

    #[test]
    fn icon_unavailable_retries_after_cooldown_without_duplicating_in_flight() {
        let t0 = Instant::now();
        assert!(should_request_icon(Demand::Idle, None, t0));
        assert!(!should_request_icon(Demand::Pending, None, t0));
        assert!(!should_request_icon(Demand::Known, None, t0));
        assert!(!should_request_icon(
            Demand::Idle,
            Some(t0),
            t0 + Duration::from_millis(500)
        ));
        assert!(should_request_icon(
            Demand::Idle,
            Some(t0),
            t0 + ICON_RETRY_COOLDOWN + Duration::from_millis(1)
        ));
    }
}
