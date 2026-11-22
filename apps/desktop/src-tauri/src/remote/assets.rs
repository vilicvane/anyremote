use crate::model::{Progress, ProgressState, WindowThumbnail};
use anyremote_session::{TaskbarState, WindowAsset, WindowAssetKind};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::Serialize;
use std::{collections::HashMap, num::NonZeroU32, sync::Arc};
use tokio::sync::watch;

pub(super) struct PendingAsset {
    pub window: u64,
    pub kind: WindowAssetKind,
    pub done: watch::Sender<Option<Result<Arc<WindowAsset>, String>>>,
}

pub(super) type AssetReads = HashMap<u64, PendingAsset>;

// Release a queued read even if its last caller leaves during semaphore admission.
struct ReadOwner<'a> {
    session: &'a super::RemoteSession,
    id: u64,
}

impl Drop for ReadOwner<'_> {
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
    pub(crate) async fn read_asset(
        &self,
        key: &str,
        kind: WindowAssetKind,
    ) -> Result<WindowAsset, String> {
        let (session, connection, window, id, mut reply, owner) = {
            let mut state = self.observer.observed.lock().unwrap();
            let (session, connection) = state
                .connection
                .filter(|_| state.allowed)
                .ok_or("窗口访问已结束。")?;
            let window = key
                .strip_prefix(&format!("w-{session}-{connection}-"))
                .and_then(|id| id.parse().ok())
                .ok_or("窗口所属连接已变化。")?;
            if let Some((id, read)) = state
                .reads
                .iter()
                .find(|(_, r)| r.kind == kind && r.window == window)
            {
                (
                    session,
                    connection,
                    window,
                    *id,
                    read.done.subscribe(),
                    None,
                )
            } else {
                if state.reads.len() >= 16 {
                    return Err("窗口资产请求已满。".into());
                }
                state.next_id = state.next_id.checked_add(1).ok_or("操作标识已耗尽。")?;
                let id = state.next_id;
                let (done, reply) = watch::channel(None);
                state.reads.insert(id, PendingAsset { window, kind, done });
                (
                    session,
                    connection,
                    window,
                    id,
                    reply,
                    Some(ReadOwner { session: self, id }),
                )
            }
        };
        let request = async {
            let _permit = if owner.is_some() {
                // The host permits one catalog capture at a time. UI and Shell share this queue.
                let pool = if kind == WindowAssetKind::Thumbnail {
                    &self.thumbnail_slot
                } else {
                    &self.metadata_slots
                };
                let permit = pool.acquire().await.map_err(|_| "连接已结束。")?;
                {
                    let runtime = self.runtime.lock().unwrap();
                    let state = self.observer.observed.lock().unwrap();
                    if !state.allowed
                        || state.connection != Some((session, connection))
                        || !state.reads.contains_key(&id)
                    {
                        return Err("窗口已变化。".into());
                    }
                    runtime
                        .client
                        .as_ref()
                        .ok_or("Windows Remote 未连接。")?
                        .read_window_asset(id, connection, window, kind)
                        .map_err(|e| e.to_string())?;
                }
                Some(permit)
            } else {
                None
            };
            reply.changed().await.map_err(|_| "远端窗口已变化。")?;
            reply
                .borrow()
                .clone()
                .ok_or("远端窗口已变化。")?
                .map(|asset| (*asset).clone())
        };
        // Include admission and capture so a stalled native provider cannot exhaust the queue.
        tokio::time::timeout(std::time::Duration::from_secs(8), request)
            .await
            .map_err(|_| "获取窗口资产超时。".to_string())?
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
            WindowAsset::Icon(bitmap) | WindowAsset::Thumbnail(bitmap) => {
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
