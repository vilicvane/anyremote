//! Serializable IME operations. All text positions are UTF-16 units.
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};

pub const MAX_TEXT: usize = 4096;

/// A single logical line break per text-store position. Some stores accept
/// CRLF but corrupt the returned composition range when the length contracts.
pub fn text_store_newlines(text: &[u16]) -> Vec<u16> {
    let mut result = Vec::with_capacity(text.len());
    let mut i = 0;
    while i < text.len() {
        if text[i] == 13 {
            result.push(10);
            i += usize::from(text.get(i + 1) == Some(&10));
        } else {
            result.push(text[i]);
        }
        i += 1;
    }
    result
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Preedit {
    pub text: Vec<u16>,
    pub cursor: u32,
    pub attributes: Vec<u8>,
}
pub fn boundary(text: &[u16], offset: usize) -> bool {
    offset <= text.len()
        && !(offset > 0
            && offset < text.len()
            && (0xd800..=0xdbff).contains(&text[offset - 1])
            && (0xdc00..=0xdfff).contains(&text[offset]))
}
pub fn validate_text(text: &[u16]) -> Result<()> {
    ensure!(
        text.len() <= MAX_TEXT,
        "IME text exceeds bounded transaction"
    );
    ensure!(String::from_utf16(text).is_ok(), "malformed UTF-16");
    ensure!(!text.contains(&0), "embedded NUL is unsupported");
    Ok(())
}
impl Preedit {
    /// Editors may store CRLF as a single CR/LF (or expand a single newline).
    /// Remap positions only for this documented text-store representation change;
    /// arbitrary replacement/truncation must not silently move attributes/caret.
    pub fn for_document(&self, actual: Vec<u16>) -> Result<Self> {
        self.validate()?;
        validate_text(&actual)?;
        let (mut source, mut target) = (0, 0);
        let mut attributes = Vec::with_capacity(actual.len());
        let mut cursor = 0;
        while source < self.text.len() && target < actual.len() {
            let newline = matches!(self.text[source], 10 | 13);
            ensure!(
                if newline {
                    matches!(actual[target], 10 | 13)
                } else {
                    self.text[source] == actual[target]
                },
                "APP changed composition text"
            );
            let source_len = if self.text[source] == 13 && self.text.get(source + 1) == Some(&10) {
                2
            } else {
                1
            };
            let target_len = if actual[target] == 13 && actual.get(target + 1) == Some(&10) {
                2
            } else {
                1
            };
            attributes.extend(std::iter::repeat_n(self.attributes[source], target_len));
            if self.cursor as usize > source {
                cursor = (target + target_len) as u32;
            }
            source += source_len;
            target += target_len;
        }
        ensure!(
            source == self.text.len() && target == actual.len(),
            "APP truncated composition text"
        );
        let mapped = Self {
            text: actual,
            cursor,
            attributes,
        };
        mapped.validate()?;
        Ok(mapped)
    }
    pub fn validate(&self) -> Result<()> {
        validate_text(&self.text)?;
        ensure!(
            boundary(&self.text, self.cursor as usize),
            "IME cursor splits text"
        );
        ensure!(
            self.attributes.len() == self.text.len(),
            "IME attribute length mismatch"
        );
        ensure!(
            self.attributes.iter().all(|a| *a <= 5),
            "unknown IME display attribute"
        );
        ensure!(
            (1..self.text.len())
                .all(|i| boundary(&self.text, i) || self.attributes[i - 1] == self.attributes[i]),
            "attribute splits surrogate pair"
        );
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Operation {
    Snapshot,
    Abort {
        composition: u64,
    },
    Begin {
        context: u64,
        composition: u64,
    },
    Update {
        composition: u64,
        serial: u64,
        preedit: Preedit,
    },
    Commit {
        composition: u64,
        serial: u64,
        text: Vec<u16>,
    },
    Cancel {
        composition: u64,
        serial: u64,
    },
}
impl Operation {
    pub fn diagnostic(&self) -> serde_json::Value {
        let mut value = serde_json::json!(self);
        if let Self::Update { preedit, .. } = self {
            value["preedit"].as_object_mut().unwrap().remove("text");
            value["preedit"]["utf16_units"] = serde_json::json!(preedit.text.len());
        }
        if let Self::Commit { text, .. } = self {
            value.as_object_mut().unwrap().remove("text");
            value["utf16_units"] = serde_json::json!(text.len());
        }
        value
    }
    pub fn validate(&self) -> Result<()> {
        match self {
            Self::Snapshot => {}
            Self::Abort { composition } => ensure!(*composition != 0, "empty IME identity"),
            Self::Begin {
                context,
                composition,
                ..
            } => ensure!(*context != 0 && *composition != 0, "empty IME identity"),
            Self::Update {
                composition,
                serial,
                preedit,
            } => {
                ensure!(*composition != 0 && *serial != 0, "empty IME sequence");
                preedit.validate()?;
            }
            Self::Commit {
                composition,
                serial,
                text,
            } => {
                ensure!(*composition != 0 && *serial != 0, "empty IME sequence");
                validate_text(text)?;
            }
            Self::Cancel {
                composition,
                serial,
            } => ensure!(*composition != 0 && *serial != 0, "empty IME sequence"),
        }
        Ok(())
    }
}

#[derive(Debug, Default, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Context {
    pub epoch: u64,
    pub revision: u64,
    pub hwnd: u64,
    pub supported: bool,
    pub read_only: bool,
    pub sensitive: bool,
    pub transitory: bool,
    pub input_scopes: Vec<i32>,
    pub surrounding: Option<Surrounding>,
    pub detail: String,
    pub selection: Option<[i32; 2]>,
    /// Screen physical pixels. Never reuse these across a changed source geometry.
    pub caret: Option<[i32; 4]>,
    pub clipped: bool,
    pub composition: Option<u64>,
    pub terminal: Option<Terminal>,
}
impl Context {
    pub fn diagnostic(&self) -> serde_json::Value {
        let mut value = serde_json::json!(self);
        value["surrounding"] = self
            .surrounding
            .as_ref()
            .map_or(serde_json::Value::Null, |text| {
                serde_json::json!({"utf16_units":text.text.len(),
                "selection":text.selection,"composition":text.composition})
            });
        value
    }
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.detail.len() <= 4096 && self.input_scopes.len() <= 128,
            "IME context exceeds limits"
        );
        ensure!(
            !self.supported
                || (self.epoch != 0 && self.hwnd != 0 && !self.read_only && !self.sensitive),
            "invalid writable IME context"
        );
        ensure!(self.composition != Some(0), "empty composition identity");
        if let Some(t) = &self.terminal {
            ensure!(
                t.composition != 0 && t.reason.len() <= 256,
                "invalid IME terminal"
            );
        }
        if let Some([start, length]) = self.selection {
            ensure!(
                start >= 0 && length >= 0 && start.checked_add(length).is_some(),
                "invalid text selection"
            );
        }
        if let Some([left, top, right, bottom]) = self.caret {
            ensure!(
                left <= right
                    && top <= bottom
                    && [left, top, right, bottom]
                        .iter()
                        .all(|v| v.unsigned_abs() <= 65536),
                "invalid IME caret"
            );
        }
        ensure!(
            !self.sensitive || (self.selection.is_none() && self.caret.is_none()),
            "protected context leaked text geometry"
        );
        if let Some(text) = &self.surrounding {
            ensure!(
                self.supported && !self.sensitive,
                "unavailable context leaked document text"
            );
            text.validate()?;
        }
        Ok(())
    }
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Surrounding {
    pub text: Vec<u16>,
    /// UTF-16 offset and length relative to this bounded text excerpt.
    pub selection: [u32; 2],
    pub composition: Option<[u32; 2]>,
}
impl Surrounding {
    pub fn validate(&self) -> Result<()> {
        validate_text(&self.text)?;
        for [start, len] in std::iter::once(self.selection).chain(self.composition) {
            let end = start
                .checked_add(len)
                .ok_or_else(|| anyhow::anyhow!("text range overflow"))?;
            ensure!(
                boundary(&self.text, start as usize) && boundary(&self.text, end as usize),
                "text range outside excerpt or splits surrogate"
            );
        }
        Ok(())
    }
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Terminal {
    pub composition: u64,
    pub reason: String,
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Reply {
    pub accepted: bool,
    pub detail: String,
    pub context: Context,
}

/// Ordered transaction identities are independent of network request sequences.
/// Retransmitting a terminal operation cannot apply it to a later composition.
#[derive(Default)]
pub struct Transactions {
    pub highest: u64,
    pub active: Option<(u64, u64)>,
    pub terminal: Option<Terminal>,
}
impl Transactions {
    pub fn begin(&mut self, id: u64) -> Result<()> {
        ensure!(
            id > self.highest && self.active.is_none(),
            "stale or overlapping composition"
        );
        self.highest = id;
        self.active = Some((id, 0));
        Ok(())
    }
    pub fn check(&self, id: u64, serial: u64) -> Result<()> {
        ensure!(self.active.is_some_and(|(current,last)| current==id && last.checked_add(1)==Some(serial)), "stale, missing or duplicate IME operation");
        Ok(())
    }
    pub fn applied(&mut self, id: u64, serial: u64) {
        self.active = Some((id, serial));
    }
    pub fn end(&mut self, reason: &str) {
        if let Some((composition, _)) = self.active.take() {
            self.terminal = Some(Terminal {
                composition,
                reason: reason.into(),
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn diagnostic_projection_removes_text_without_mutating_wire_data() {
        let preedit = Preedit {
            text: vec![65, 66],
            cursor: 2,
            attributes: vec![0, 0],
        };
        let update = Operation::Update {
            composition: 1,
            serial: 1,
            preedit,
        };
        assert!(update.diagnostic()["preedit"].get("text").is_none());
        assert_eq!(update.diagnostic()["preedit"]["utf16_units"], 2);
        assert_eq!(
            serde_json::to_value(&update).unwrap()["preedit"]["text"][0],
            65
        );
        let commit = Operation::Commit {
            composition: 1,
            serial: 2,
            text: vec![65, 66],
        };
        assert!(commit.diagnostic().get("text").is_none());
        assert_eq!(commit.diagnostic()["utf16_units"], 2);
    }
    #[test]
    fn editor_newline_normalization_preserves_caret_and_attributes() {
        let p = Preedit {
            text: "a\r\n😀b".encode_utf16().collect(),
            cursor: 5,
            attributes: vec![0, 1, 1, 2, 2, 3],
        };
        let mapped = p.for_document("a\r😀b".encode_utf16().collect()).unwrap();
        assert_eq!(mapped.cursor, 4);
        assert_eq!(mapped.attributes, vec![0, 1, 2, 2, 3]);
        assert_eq!(mapped.for_document(p.text.clone()).unwrap(), p);
        assert!(p.for_document("a\r😀".encode_utf16().collect()).is_err());
        assert!(p.for_document("A\r😀b".encode_utf16().collect()).is_err());
        let canonical = text_store_newlines(&p.text);
        assert_eq!(String::from_utf16(&canonical).unwrap(), "a\n😀b");
        assert_eq!(p.for_document(canonical).unwrap().cursor, 4);
    }
    #[test]
    fn document_context_rejects_sensitive_text_and_surrogate_ranges() {
        let mut c = Context {
            epoch: 1,
            hwnd: 1,
            supported: true,
            surrounding: Some(Surrounding {
                text: "a😀b".encode_utf16().collect(),
                selection: [1, 2],
                composition: None,
            }),
            ..Default::default()
        };
        c.validate().unwrap();
        c.surrounding.as_mut().unwrap().selection = [2, 1];
        assert!(c.validate().is_err());
        c.surrounding.as_mut().unwrap().selection = [1, 2];
        c.sensitive = true;
        assert!(c.validate().is_err());
        c.supported = false;
        assert!(c.validate().is_err());
        c.surrounding = None;
        c.validate().unwrap();
        c.caret = Some([1, 2, 3, 4]);
        assert!(c.validate().is_err());
    }
    #[test]
    fn exhausted_sequence_does_not_wrap_into_a_valid_operation() {
        let t = Transactions {
            highest: 7,
            active: Some((7, u64::MAX)),
            terminal: None,
        };
        assert!(t.check(7, 0).is_err());
        assert!(t.check(7, 1).is_err());
        assert!(
            Operation::Begin {
                context: 0,
                composition: 1
            }
            .validate()
            .is_err()
        );
        assert!(
            Operation::Commit {
                composition: 1,
                serial: 1,
                text: vec![0]
            }
            .validate()
            .is_err()
        );
    }
    #[test]
    fn stale_operations_never_mutate_a_new_composition() {
        let mut t = Transactions::default();
        t.begin(1).unwrap();
        t.check(1, 1).unwrap();
        t.applied(1, 1);
        assert!(t.check(1, 1).is_err());
        assert!(t.check(1, 3).is_err());
        assert!(t.begin(2).is_err());
        t.end("cancelled");
        t.begin(2).unwrap();
        assert!(t.check(1, 2).is_err());
        assert!(t.begin(1).is_err());
        t.check(2, 1).unwrap();
    }
    #[test]
    fn unicode_bounds_and_attributes_are_validated() {
        let mut p = Preedit {
            text: "a😀中".encode_utf16().collect(),
            cursor: 3,
            attributes: vec![0; 4],
        };
        p.validate().unwrap();
        p.cursor = 2;
        assert!(p.validate().is_err());
        p.cursor = 3;
        p.attributes[2] = 1;
        assert!(p.validate().is_err());
        assert!(validate_text(&[0xd800]).is_err());
        assert!(validate_text(&vec![65; MAX_TEXT + 1]).is_err());
    }
}
