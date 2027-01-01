use crate::model::{Progress, ProgressState, WindowThumbnail};
use anyremote_session::{TaskbarState, WindowAsset, WindowAssetKind};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::Serialize;
use std::{collections::HashMap, num::NonZeroU32, sync::Arc};
use tokio::sync::watch;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum AssetTarget {
    Window(u64, WindowAssetKind),
    LauncherIcon(String),
}

pub(super) struct PendingAsset {
    pub target: AssetTarget,
    pub done: watch::Sender<Option<Result<Arc<WindowAsset>, String>>>,
}

pub(super) type AssetReads = HashMap<u64, PendingAsset>;

const MAX_PENDING_ASSET_READS: usize = 64;
const MAX_CACHED_LAUNCHER_ICONS: usize = 256;

impl super::Observer {
    pub(super) fn complete_asset(
        &self,
        id: u64,
        connection_id: u64,
        target: AssetTarget,
        asset: WindowAsset,
    ) {
        let (read, current) = {
            let mut state = self.observed.lock().unwrap();
            let Some(read) = state.reads.remove(&id) else {
                return;
            };
            let current = state.connection.filter(|(_, connection)| {
                *connection == connection_id
                    && state.allowed
                    && read.target == target
                    && match &target {
                        AssetTarget::Window(..) => true,
                        AssetTarget::LauncherIcon(launcher) => {
                            state.launcher_icons && state.accepts_launcher_icon(launcher)
                        }
                    }
            });
            if current.is_some()
                && let AssetTarget::LauncherIcon(launcher) = &target
                && state.launcher_icon_cache.len() < MAX_CACHED_LAUNCHER_ICONS
            {
                state
                    .launcher_icon_cache
                    .insert(launcher.clone(), asset.clone());
            }
            (read, current)
        };
        let result =
            current
                .ok_or_else(|| "远端目标已变化。".into())
                .map(|(session, connection)| {
                    if let AssetTarget::Window(window, _) = target {
                        crate::shell::apply_remote_viewer_asset(
                            &self.attempt.window(session, connection, window),
                            &asset,
                        );
                    }
                    Arc::new(asset)
                });
        let _ = read.done.send(Some(result));
    }
}

// Release a queued read if the driver task is cancelled or panics.
struct ReadOwner {
    session: super::RemoteSession,
    id: u64,
}

impl Drop for ReadOwner {
    fn drop(&mut self) {
        self.session
            .observer
            .observed
            .lock()
            .unwrap()
            .reads
            .remove(&self.id);
    }
}

impl super::RemoteSession {
    fn fail_pending_read(&self, id: u64, error: String) {
        let read = self.observer.observed.lock().unwrap().reads.remove(&id);
        if let Some(read) = read {
            let _ = read.done.send(Some(Err(error)));
        }
    }

    async fn drive_asset_read(
        self,
        session: u64,
        connection: u64,
        target: AssetTarget,
        id: u64,
        kind: WindowAssetKind,
    ) {
        let _owner = ReadOwner {
            session: self.clone(),
            id,
        };
        // The host permits one catalog capture at a time. UI and Shell share
        // this queue. Bound queue waiting separately from the per-capture
        // timeout so hovering a strip of 8+ windows does not starve later tabs
        // before their turn begins, and coalesced waiters share the same
        // queue + flight budget as the leader even if the leader cancels.
        let pool = if kind == WindowAssetKind::Thumbnail {
            &self.thumbnail_slot
        } else {
            &self.metadata_slots
        };
        let _permit =
            match tokio::time::timeout(std::time::Duration::from_secs(25), pool.acquire()).await {
                Ok(Ok(permit)) => permit,
                Ok(Err(_)) => {
                    self.fail_pending_read(id, "连接已结束。".into());
                    return;
                }
                Err(_) => {
                    self.fail_pending_read(id, "获取窗口资产排队超时。".into());
                    return;
                }
            };
        let mut flight_rx = {
            let runtime = self.runtime.lock().unwrap();
            let mut state = self.observer.observed.lock().unwrap();
            let Some(pending) = state.reads.get(&id) else {
                return;
            };
            // All callers dropped while queued for a permit: skip the host RPC.
            if pending.done.is_closed() {
                state.reads.remove(&id);
                return;
            }
            if !state.allowed
                || state.connection != Some((session, connection))
                || matches!(&target, AssetTarget::LauncherIcon(lid) if !state.launcher_icons || !state.accepts_launcher_icon(lid))
            {
                let read = state.reads.remove(&id);
                drop(state);
                drop(runtime);
                if let Some(read) = read {
                    let _ = read.done.send(Some(Err("窗口已变化。".into())));
                }
                return;
            }
            let Some(client) = runtime.client.as_ref() else {
                let read = state.reads.remove(&id);
                drop(state);
                drop(runtime);
                if let Some(read) = read {
                    let _ = read.done.send(Some(Err("Windows Remote 未连接。".into())));
                }
                return;
            };
            let mut rx = pending.done.subscribe();
            let send_result = match target {
                AssetTarget::Window(window, kind) => {
                    client.read_window_asset(id, connection, window, kind)
                }
                AssetTarget::LauncherIcon(launcher) => {
                    client.read_launcher_icon(id, connection, launcher)
                }
            };
            if let Err(error) = send_result {
                let read = state.reads.remove(&id);
                drop(state);
                drop(runtime);
                if let Some(read) = read {
                    let _ = read.done.send(Some(Err(error.to_string())));
                }
                return;
            }
            rx.borrow_and_update();
            rx
        };
        // Bound the active host roundtrip once this request actually enters flight.
        if tokio::time::timeout(
            std::time::Duration::from_secs(8),
            flight_rx.wait_for(|value| value.is_some()),
        )
        .await
        .is_err()
        {
            self.fail_pending_read(id, "获取窗口资产超时。".into());
        }
    }

    pub(crate) async fn read_asset(
        &self,
        key: &str,
        kind: WindowAssetKind,
    ) -> Result<WindowAsset, String> {
        // `ReadWindowAsset` checks catalog observation synchronously on the host
        // at admission and completion. Retry transient WinEvent observation races
        // so newly opened apps do not lose their launcher/taskbar icons or thumbnails.
        const ASSET_OBSERVATION_RETRIES: usize = 5;
        const ASSET_OBSERVATION_RETRY_DELAY: std::time::Duration =
            std::time::Duration::from_millis(40);

        for attempt in 0..=ASSET_OBSERVATION_RETRIES {
            match self.read_asset_once(key, kind).await {
                Ok(asset) => return Ok(asset),
                Err(error)
                    if attempt < ASSET_OBSERVATION_RETRIES
                        && (error.contains("window changed during observation")
                            || error.contains("catalog asset workers are busy")
                            || error.contains("thumbnail capture is busy")) =>
                {
                    tokio::time::sleep(ASSET_OBSERVATION_RETRY_DELAY).await;
                }
                Err(error) => return Err(error),
            }
        }
        unreachable!("bounded asset retry loop always returns")
    }

    async fn read_asset_once(
        &self,
        key: &str,
        kind: WindowAssetKind,
    ) -> Result<WindowAsset, String> {
        let mut reply = {
            let mut state = self.observer.observed.lock().unwrap();
            let (session, connection) = state
                .connection
                .filter(|_| state.allowed)
                .ok_or("窗口访问已结束。")?;
            let target = if let Some(window) = key
                .strip_prefix(&format!("w-{session}-{connection}-"))
                .and_then(|id| id.parse().ok())
            {
                AssetTarget::Window(window, kind)
            } else if kind == WindowAssetKind::Icon
                && let Some(launcher) = key.strip_prefix(&format!("launch-{session}-{connection}-"))
            {
                if !state.accepts_launcher_icon(launcher) {
                    return Err("远端应用已不可用。".into());
                }
                if !state.launcher_icons {
                    return Ok(WindowAsset::Unavailable(kind));
                }
                if let Some(cached) = state.launcher_icon_cache.get(launcher) {
                    return Ok(cached.clone());
                }
                AssetTarget::LauncherIcon(launcher.to_owned())
            } else {
                return Err("目标所属连接已变化。".into());
            };
            if let Some((_, read)) = state.reads.iter().find(|(_, r)| r.target == target) {
                read.done.subscribe()
            } else {
                if state.reads.len() >= MAX_PENDING_ASSET_READS {
                    return Err("窗口资产请求已满。".into());
                }
                state.next_id = state.next_id.checked_add(1).ok_or("操作标识已耗尽。")?;
                let id = state.next_id;
                let (done, reply) = watch::channel(None);
                state.reads.insert(
                    id,
                    PendingAsset {
                        target: target.clone(),
                        done,
                    },
                );
                tokio::spawn(
                    self.clone()
                        .drive_asset_read(session, connection, target, id, kind),
                );
                reply
            }
        };
        let result = reply
            .wait_for(|value| value.is_some())
            .await
            .map_err(|_| "远端窗口已变化。".to_string())?
            .clone()
            .ok_or_else(|| "远端窗口已变化。".to_string())?;
        result.map(|asset| (*asset).clone())
    }
}

/// The renderer receives only locally encoded pixels or a confirmed fraction.
#[derive(Serialize)]
#[serde(rename_all = "camelCase", tag = "kind", content = "value")]
pub(crate) enum Artwork {
    Image(WindowThumbnail),
    Progress(Progress),
    Unavailable,
}

impl Artwork {
    pub(crate) fn from_asset(asset: WindowAsset) -> Result<Self, String> {
        match asset {
            WindowAsset::Icon(bitmap) => {
                let width = NonZeroU32::new(bitmap.width).ok_or("无效的图像宽度。")?;
                let height = NonZeroU32::new(bitmap.height).ok_or("无效的图像高度。")?;
                let mut encoded = Vec::new();
                let mut encoder = png::Encoder::new(&mut encoded, width.get(), height.get());
                encoder.set_color(png::ColorType::Rgba);
                encoder.set_depth(png::BitDepth::Eight);
                encoder.set_compression(png::Compression::Fast);
                let mut writer = encoder.write_header().map_err(|e| e.to_string())?;
                writer
                    .write_image_data(&bitmap.rgba)
                    .map_err(|e| e.to_string())?;
                writer.finish().map_err(|e| e.to_string())?;
                Ok(Self::Image(WindowThumbnail {
                    url: format!("data:image/png;base64,{}", STANDARD.encode(encoded)),
                    width,
                    height,
                }))
            }
            WindowAsset::Thumbnail(image) => {
                let width = NonZeroU32::new(image.width).ok_or("无效的图像宽度。")?;
                let height = NonZeroU32::new(image.height).ok_or("无效的图像高度。")?;
                if !image.png.starts_with(b"\x89PNG\r\n\x1a\n") {
                    return Err("无效的缩略图格式。".into());
                }
                Ok(Self::Image(WindowThumbnail {
                    url: format!("data:image/png;base64,{}", STANDARD.encode(&image.png)),
                    width,
                    height,
                }))
            }
            WindowAsset::TaskbarProgress(progress) => {
                let state = match progress.state {
                    TaskbarState::None => return Ok(Self::Unavailable),
                    TaskbarState::Normal => ProgressState::Normal,
                    TaskbarState::Paused => ProgressState::Paused,
                    TaskbarState::Error => ProgressState::Error,
                    TaskbarState::Indeterminate => ProgressState::Indeterminate,
                };
                let value = match progress.value {
                    Some(value) if value.total > 0 && value.completed <= value.total => {
                        (u128::from(value.completed) * 100 / u128::from(value.total)) as u8
                    }
                    None if state == ProgressState::Indeterminate => 0,
                    _ => return Ok(Self::Unavailable),
                };
                Ok(Self::Progress(Progress { state, value }))
            }
            WindowAsset::Unavailable(_) => Ok(Self::Unavailable),
        }
    }
}
