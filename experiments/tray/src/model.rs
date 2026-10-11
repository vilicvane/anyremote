//! Merge only fields explicitly present in the captured Win32 call.
use crate::images::IconPixels;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Snapshot {
    pub present: Option<bool>,
    pub callback: Option<u32>,
    pub version: Option<u32>,
    pub tip: Option<String>,
    pub state: u32,
    pub known_state_mask: u32,
    pub icon: Option<IconPixels>,
}

impl Snapshot {
    pub fn apply(&mut self, e: &serde_json::Value) {
        if e["kind"] != "capture" || e["ok"] != true {
            return;
        }
        match e["operation"].as_u64().unwrap() {
            2 => {
                *self = Self::default();
                self.present = Some(false);
                return;
            }
            4 => {
                self.version = e["version"].as_u64().map(|v| v as u32);
                return;
            }
            0 => {
                *self = Self::default();
                self.present = Some(true);
                self.version = Some(0);
                self.known_state_mask = u32::MAX;
            }
            1 => {
                self.present = Some(true);
            }
            _ => return,
        }
        if let Some(n) = e["callback"].as_u64() {
            self.callback = Some(n as u32);
        }
        if let Some(s) = e["tip"].as_str() {
            self.tip = Some(s.to_owned());
        }
        if e["flags"].as_u64().unwrap_or(0) & 2 != 0 {
            // A source replacement whose copy failed invalidates the old pixels.
            self.icon = if e["icon"].is_null() {
                None
            } else {
                Some(serde_json::from_value(e["icon"].clone()).unwrap())
            };
        }
        if let (Some(value), Some(mask)) = (e["state"].as_u64(), e["state_mask"].as_u64()) {
            let mask = mask as u32;
            self.state = (self.state & !mask) | ((value as u32) & mask);
            self.known_state_mask |= mask;
        }
    }
    pub fn complete(&self) -> bool {
        self.present == Some(false)
            || (self.present == Some(true)
                && self.callback.is_some()
                && self.version.is_some()
                && self.tip.is_some()
                && self.icon.is_some()
                && self.known_state_mask == u32::MAX)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn late_updates_never_invent_version_or_pixels() {
        let mut s = Snapshot::default();
        s.apply(&json!({"kind":"capture","ok":true,"operation":1,"tip":"changed"}));
        assert_eq!(s.present, Some(true));
        assert_eq!(s.version, None);
        assert!(!s.complete());
        s.apply(&json!({"kind":"capture","ok":false,"operation":2}));
        assert_eq!(s.present, Some(true));
        s.apply(&json!({"kind":"capture","ok":true,"operation":2}));
        assert!(s.complete());
        assert_eq!(s.present, Some(false));
    }
    #[test]
    fn state_mask_preserves_unmentioned_bits() {
        let mut s = Snapshot {
            state: 2,
            known_state_mask: 2,
            ..Default::default()
        };
        s.apply(&json!({"kind":"capture","ok":true,"operation":1,"state":1,"state_mask":1}));
        assert_eq!(s.state, 3);
        assert_eq!(s.known_state_mask, 3);
    }
    #[test]
    fn missing_replacement_pixels_invalidate_old_image() {
        let mut s = Snapshot {
            icon: Some(IconPixels {
                color: None,
                mask: crate::images::Plane {
                    width: 1,
                    height: 2,
                    bgra: vec![0; 8],
                },
            }),
            ..Default::default()
        };
        s.apply(&json!({"kind":"capture","ok":true,"operation":1,"flags":2,"icon":null}));
        assert!(s.icon.is_none());
        assert!(!s.complete());
    }
}
