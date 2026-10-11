use crate::bitmap::Image;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Tab {
    pub source: u64,
    pub parent: Option<u64>,
    pub title: String,
    pub thumbnail: Option<Image>,
    pub peek: Option<Image>,
    pub peek_offset: Option<[i32; 2]>,
}
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Snapshot {
    pub complete: bool,
    pub tabs: Vec<Tab>,
    pub active: Option<u64>,
}
impl Snapshot {
    pub fn observe(&mut self, e: &serde_json::Value) -> anyhow::Result<()> {
        if e["hr"].as_i64().is_some_and(|h| h < 0) {
            return Ok(());
        }
        let id = e["tab"].as_u64().unwrap_or_default();
        match e["kind"].as_str().unwrap_or("") {
            "register" => {
                if !self.tabs.iter().any(|t| t.source == id) {
                    self.tabs.push(Tab {
                        source: id,
                        parent: e["parent"].as_u64(),
                        title: e["title"].as_str().unwrap_or("").into(),
                        thumbnail: None,
                        peek: None,
                        peek_offset: None,
                    });
                }
            }
            "unregister" => {
                self.tabs.retain(|t| t.source != id);
                if self.active == Some(id) {
                    self.active = None;
                }
            }
            "order" => {
                if let Some(i) = self.tabs.iter().position(|t| t.source == id) {
                    let tab = self.tabs.remove(i);
                    let before = e["before"].as_u64().unwrap_or_default();
                    let at = self
                        .tabs
                        .iter()
                        .position(|t| t.source == before)
                        .unwrap_or(self.tabs.len());
                    self.tabs.insert(at, tab);
                }
            }
            "active" => self.active = Some(id),
            "thumbnail" | "peek" => {
                if let Some(tab) = self.tabs.iter_mut().find(|t| t.source == id) {
                    tab.title = e["title"].as_str().unwrap_or(&tab.title).into();
                    if e["image"].is_object() {
                        let image: Image = serde_json::from_value(e["image"].clone())?;
                        image.pixels()?;
                        if e["kind"] == "thumbnail" {
                            tab.thumbnail = Some(image);
                        } else {
                            tab.peek = Some(image);
                            tab.peek_offset = serde_json::from_value(e["offset"].clone())?;
                        }
                    } else if e["kind"] == "thumbnail" {
                        // The source successfully replaced the image, but our copy failed.
                        // Keeping prior pixels here would label stale content as current.
                        tab.thumbnail = None;
                    } else {
                        tab.peek = None;
                        tab.peek_offset = None;
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }
}
