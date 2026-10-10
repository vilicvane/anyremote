//! Partial updates must never masquerade as a complete late-attach snapshot.
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Button {
    pub id: u32,
    pub mask: i32,
    pub flags: Option<i32>,
    pub tip: Option<Vec<u16>>,
    pub bitmap: Option<u32>,
    pub icon: Option<super::images::IconPixels>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Toolbar {
    /// Complete only when the caller established that observation preceded the
    /// first publication. A successful late replay does not establish this.
    pub complete: bool,
    pub buttons: Vec<Button>,
    pub images: Option<Vec<super::images::IconPixels>>,
    #[serde(skip)]
    history_from_first_publication: bool,
}

impl Toolbar {
    /// The lab controller must establish this through launch ordering, not by
    /// inspecting a successful Add HRESULT or a synthetic shell notification.
    pub fn from_first_publication() -> Self {
        Self {
            history_from_first_publication: true,
            ..Self::default()
        }
    }

    pub fn add(&mut self, buttons: Vec<Button>, succeeded: bool) {
        if succeeded && !self.complete {
            self.complete = self.history_from_first_publication;
            self.buttons = buttons;
        }
    }

    pub fn update(&mut self, buttons: Vec<Button>, succeeded: bool) {
        if !succeeded {
            return;
        }

        for update in buttons {
            if let Some(old) = self.buttons.iter_mut().find(|b| b.id == update.id) {
                if update.mask & 1 != 0 {
                    old.bitmap = update.bitmap;
                }
                if update.mask & 2 != 0 {
                    old.icon = update.icon;
                }
                if update.mask & 4 != 0 {
                    old.tip = update.tip;
                }
                if update.mask & 8 != 0 {
                    old.flags = update.flags;
                }
                old.mask |= update.mask;
            } else if !self.complete {
                // Observation order here is NOT the original toolbar order.
                self.buttons.push(update);
            }
        }
    }

    pub fn click_word(&self, id: u32) -> anyhow::Result<usize> {
        anyhow::ensure!(self.complete, "unknown toolbar membership/order");
        let b = self
            .buttons
            .iter()
            .find(|b| b.id == id)
            .ok_or_else(|| anyhow::anyhow!("unknown ID"))?;
        let flags = b.flags.ok_or_else(|| anyhow::anyhow!("unknown flags"))?;
        anyhow::ensure!(
            flags & (1 | 8 | 16) == 0,
            "disabled, hidden, or noninteractive button"
        );
        anyhow::ensure!(
            id <= 0xffff,
            "WM_COMMAND cannot preserve an ID wider than 16 bits"
        );
        Ok((0x1800 << 16) | id as usize)
    }
}
