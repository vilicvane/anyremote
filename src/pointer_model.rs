//! Physical mouse transitions. Button ownership survives failed UP delivery.
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};

pub trait Backend {
    fn ensure_default(&self) -> Result<()>;
    fn is_down(&self, button: MouseButton) -> bool;
    fn insert(&mut self, button: MouseButton, down: bool) -> u32;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MouseButton {
    Left,
    Right,
    Middle,
    X1,
    X2,
}
impl MouseButton {
    pub const ALL: [Self; 5] = [Self::Left, Self::Right, Self::Middle, Self::X1, Self::X2];
    pub const fn bit(self) -> u8 {
        1 << (self as u8)
    }
    pub const fn virtual_key(self) -> u16 {
        match self {
            Self::Left => 1,
            Self::Right => 2,
            Self::Middle => 4,
            Self::X1 => 5,
            Self::X2 => 6,
        }
    }
    /// Raw MOUSEINPUT flags and mouseData; X buttons share flags.
    pub const fn native(self, down: bool) -> (u32, u32) {
        let (d, u, data) = match self {
            Self::Left => (0x2, 0x4, 0),
            Self::Right => (0x8, 0x10, 0),
            Self::Middle => (0x20, 0x40, 0),
            Self::X1 => (0x80, 0x100, 1),
            Self::X2 => (0x80, 0x100, 2),
        };
        (if down { d } else { u }, data)
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Buttons(u8);
impl Buttons {
    pub const fn any(self) -> bool {
        self.0 != 0
    }
    pub const fn bits(self) -> u8 {
        self.0
    }
    pub const fn contains(self, button: MouseButton) -> bool {
        self.0 & button.bit() != 0
    }
    pub fn record(&mut self, button: MouseButton, down: bool, inserted: u32) -> bool {
        if inserted != 1 || self.contains(button) == down {
            return false;
        }
        if down {
            self.0 |= button.bit();
        } else {
            self.0 &= !button.bit();
        }
        true
    }
    pub fn clear(&mut self) {
        self.0 = 0;
    }
    pub fn press_with(&mut self, button: MouseButton, backend: &mut impl Backend) -> Result<()> {
        ensure!(!self.contains(button), "button already owned");
        backend.ensure_default()?;
        ensure!(
            !backend.is_down(button),
            "button held outside this connection"
        );
        ensure!(
            self.record(button, true, backend.insert(button, true)),
            "button DOWN was not inserted"
        );
        Ok(())
    }
    pub fn release_with(&mut self, button: MouseButton, backend: &mut impl Backend) -> Result<()> {
        if !self.contains(button) {
            return Ok(());
        }
        backend.ensure_default()?;
        // The accepted DOWN can still be queued; async key state is not proof
        // that no UP is needed. Keep ownership if injection fails.
        ensure!(
            self.record(button, false, backend.insert(button, false)),
            "owned button UP failed; cleanup pending"
        );
        Ok(())
    }
    pub fn release_all_with(&mut self, backend: &mut impl Backend) -> Result<()> {
        let mut error = None;
        for button in MouseButton::ALL {
            if let Err(e) = self.release_with(button, backend) {
                error.get_or_insert(e);
            }
        }
        error.map_or(Ok(()), Err)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[derive(Default)]
    struct Fake {
        secure: bool,
        held: u8,
        fail: u8,
        inserted: Vec<(MouseButton, bool)>,
    }
    impl Backend for Fake {
        fn ensure_default(&self) -> Result<()> {
            ensure!(!self.secure, "secure desktop");
            Ok(())
        }
        fn is_down(&self, b: MouseButton) -> bool {
            self.held & b.bit() != 0
        }
        fn insert(&mut self, b: MouseButton, d: bool) -> u32 {
            if self.fail & b.bit() != 0 {
                return 0;
            }
            self.inserted.push((b, d));
            1
        }
    }
    #[test]
    fn secure_desktop_defers_owned_releases_and_cleanup_attempts_every_button() {
        let mut s = Buttons::default();
        let mut b = Fake::default();
        s.press_with(MouseButton::Left, &mut b).unwrap();
        s.press_with(MouseButton::Right, &mut b).unwrap();
        b.secure = true;
        assert!(s.release_all_with(&mut b).is_err());
        assert_eq!(b.inserted.len(), 2);
        b.secure = false;
        b.fail = MouseButton::Left.bit();
        assert!(s.release_all_with(&mut b).is_err());
        assert!(s.contains(MouseButton::Left));
        assert!(!s.contains(MouseButton::Right));
        b.fail = 0;
        s.release_all_with(&mut b).unwrap();
        assert!(!s.any());
        assert_eq!(
            b.inserted,
            vec![
                (MouseButton::Left, true),
                (MouseButton::Right, true),
                (MouseButton::Right, false),
                (MouseButton::Left, false)
            ]
        );
    }
    #[test]
    fn local_button_is_never_acquired_or_released() {
        let mut b = Fake {
            held: MouseButton::X1.bit(),
            ..Default::default()
        };
        let mut s = Buttons::default();
        assert!(s.press_with(MouseButton::X1, &mut b).is_err());
        s.release_all_with(&mut b).unwrap();
        assert!(b.inserted.is_empty());
    }
    #[test]
    fn independent_buttons_keep_ownership_when_one_release_fails() {
        let mut s = Buttons::default();
        for b in MouseButton::ALL {
            assert!(s.record(b, true, 1));
        }
        assert!(!s.record(MouseButton::Right, false, 0));
        for b in [
            MouseButton::Left,
            MouseButton::X1,
            MouseButton::Middle,
            MouseButton::X2,
        ] {
            assert!(s.record(b, false, 1));
        }
        assert_eq!(s.bits(), MouseButton::Right.bit());
        assert!(s.record(MouseButton::Right, false, 1));
        assert!(!s.any());
    }
    #[test]
    fn rejected_down_cannot_be_released_and_duplicate_down_is_not_owned_twice() {
        let mut s = Buttons::default();
        assert!(!s.record(MouseButton::Right, true, 0));
        assert!(!s.record(MouseButton::Right, false, 1));
        assert!(s.record(MouseButton::Right, true, 1));
        assert!(!s.record(MouseButton::Right, true, 1));
        assert_eq!(s.bits(), MouseButton::Right.bit());
    }
}
