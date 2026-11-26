use super::{Attempt, Completion, RemoteSession};
use crate::model::MicrophoneTarget;
use anyremote_debug_client::EmbeddedDirectory;
use anyremote_session::{Attachment, ViewTarget};
use tokio::sync::oneshot;

fn authorized(source: &EmbeddedDirectory) -> Option<&Attachment> {
    let (selected, capability) = (source.selected_attachment?, source.microphone_attachment?);
    (source.connected && source.remote_allowed && selected == capability)
        .then(|| {
            source
                .attachments
                .iter()
                .find(|a| a.id == selected && Some(a.connection_id) == source.connection_id)
        })
        .flatten()
}

pub(super) fn target(
    source: &EmbeddedDirectory,
    attempt: Attempt,
    session: u64,
    connection: u64,
) -> Option<MicrophoneTarget> {
    let attachment = authorized(source)?;
    let target_id = match attachment.target {
        ViewTarget::Window { window_id, .. } => format!("w-{session}-{connection}-{window_id}"),
        ViewTarget::Desktop { display_id } => format!("d-{session}-{connection}-{display_id}"),
    };
    Some(MicrophoneTarget {
        target_id: attempt.bind(target_id),
        token: attempt.bind(format_args!("m-{session}-{connection}-{}", attachment.id)),
        enabled: source.microphone_enabled,
    })
}

#[derive(Default)]
pub(super) struct Observation {
    scope: Option<(u64, u64, u64)>,
    enabled: bool,
    pub pending: Option<(u64, Completion)>,
}
impl Observation {
    pub fn clear(&mut self) {
        *self = Self::default();
    }
    pub fn observe(&mut self, source: &EmbeddedDirectory) {
        let scope = source
            .session_id
            .zip(source.connection_id)
            .zip(authorized(source))
            .map(|((s, c), a)| (s, c, a.id));
        if self.scope != scope {
            self.pending = None;
        }
        self.scope = scope;
        self.enabled = scope.is_some() && source.microphone_enabled;
    }
    fn request(&self, token: &str) -> Result<(u64, u64), String> {
        if let Some((session, connection, attachment)) = self.scope
            && token == format!("m-{session}-{connection}-{attachment}")
        {
            Ok((connection, attachment))
        } else {
            Err("这个映射的麦克风授权已结束。".into())
        }
    }
}
impl RemoteSession {
    pub(crate) async fn set_microphone(&self, token: String, enabled: bool) -> Result<(), String> {
        let result = {
            let runtime = self.runtime.lock().unwrap();
            let client = runtime.client.as_ref().ok_or("Windows Remote 未连接。")?;
            let mut state = self.observer.observed.lock().unwrap();
            let (connection, attachment) = state.microphone.request(&token)?;
            if state.microphone.pending.is_some() {
                return Err("正在切换麦克风。".into());
            }
            if state.microphone.enabled == enabled {
                return Ok(());
            }
            state.next_id = state.next_id.checked_add(1).ok_or("操作标识已耗尽。")?;
            let id = state.next_id;
            let (done, result) = oneshot::channel();
            client
                .set_microphone(id, connection, attachment, enabled)
                .map_err(|e| e.to_string())?;
            state.microphone.pending = Some((id, done));
            result
        };
        result
            .await
            .map_err(|_| "映射已结束，麦克风操作已失效。".to_string())?
    }
}
