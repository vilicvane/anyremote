use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Directory {
    pub revision: u64,
    pub mode: String,
    pub backends: Vec<Backend>,
    pub applications: Vec<Application>,
    pub windows: Vec<RemoteWindow>,
    pub documents: Vec<Document>,
    pub media_sessions: Vec<MediaSession>,
    pub mappings: Vec<Mapping>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Backend {
    pub id: String,
    pub name: String,
    pub hostname: String,
    pub description: String,
    pub status: String,
    pub latency_ms: Option<u32>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Application {
    pub id: String,
    pub backend_id: String,
    pub name: String,
    pub kind: String,
    pub capabilities: Capabilities,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Capabilities {
    pub recent_documents: bool,
    pub media: bool,
    pub progress: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteWindow {
    pub id: String,
    pub application_id: String,
    pub title: String,
    pub subtitle: String,
    pub progress: Option<Progress>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Progress {
    pub state: ProgressState,
    pub value: u8,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum ProgressState {
    Normal,
    Paused,
    Error,
    Indeterminate,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Document {
    pub id: String,
    pub application_id: String,
    pub window_id: String,
    pub name: String,
    pub location: String,
    pub modified_at: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MediaSession {
    pub id: String,
    pub application_id: String,
    pub playing: bool,
    pub track_index: usize,
    pub tracks: Vec<Track>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Track {
    pub title: String,
    pub artist: String,
    pub duration: String,
}

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum MediaAction {
    Toggle,
    Previous,
    Next,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Mapping {
    pub window_id: String,
    pub document_id: Option<String>,
}

impl Directory {
    pub fn demo() -> Result<Self, serde_json::Error> {
        serde_json::from_str(include_str!("../../src/demo/workspace.json"))
    }

    pub fn window(&self, id: &str) -> Result<&RemoteWindow, String> {
        self.windows
            .iter()
            .find(|window| window.id == id)
            .ok_or_else(|| "这个窗口已不可用，请刷新窗口列表。".into())
    }

    pub fn validate_open(
        &self,
        id: &str,
        document_id: Option<&str>,
    ) -> Result<&RemoteWindow, String> {
        let window = self.window(id)?;
        let app = self
            .applications
            .iter()
            .find(|app| app.id == window.application_id)
            .ok_or("应用已不可用。")?;
        if !self
            .backends
            .iter()
            .any(|backend| backend.id == app.backend_id && backend.status == "online")
        {
            return Err("后端已离线，请连接后重试。".into());
        }
        if let Some(document_id) = document_id
            && (!app.capabilities.recent_documents
                || !self
                    .documents
                    .iter()
                    .any(|doc| doc.id == document_id && doc.window_id == id))
        {
            return Err("这个文件不属于当前窗口。".into());
        }
        Ok(window)
    }

    pub fn control_media(&mut self, id: &str, action: MediaAction) -> Result<(), String> {
        let session = self
            .media_sessions
            .iter_mut()
            .find(|session| session.id == id)
            .ok_or("媒体会话已结束。")?;
        match action {
            MediaAction::Toggle => session.playing = !session.playing,
            MediaAction::Previous => {
                session.track_index =
                    (session.track_index + session.tracks.len() - 1) % session.tracks.len()
            }
            MediaAction::Next => {
                session.track_index = (session.track_index + 1) % session.tracks.len()
            }
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "model_tests.rs"]
mod tests;
