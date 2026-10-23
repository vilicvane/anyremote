use crate::{Error, Failure};
use serde::{Deserialize, Serialize};

/// Maximum UTF-16 units in one preedit, commit or surrounding-text excerpt.
pub const MAX_TEXT: usize = 4096;

/// Convert CRLF and bare CR to one LF per logical text-store position.
/// The transmitted text remains unchanged; adapters apply this only to the
/// editor representation and use [`Preedit::for_document`] to map positions.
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

/// Whether a UTF-16 offset lies in the text without splitting a surrogate pair.
/// Call [`validate_text`] separately to establish that the text itself is valid.
pub fn boundary(text: &[u16], offset: usize) -> bool {
    offset <= text.len()
        && !(offset > 0
            && offset < text.len()
            && (0xd800..=0xdbff).contains(&text[offset - 1])
            && (0xdc00..=0xdfff).contains(&text[offset]))
}

/// Validate bounded UTF-16 without allocating a decoded string.
pub fn validate_text(text: &[u16]) -> Result<(), Error> {
    if text.len() > MAX_TEXT {
        return Err(Error::TextTooLong);
    }
    if char::decode_utf16(text.iter().copied()).any(|ch| ch.is_err()) {
        return Err(Error::InvalidUtf16);
    }
    if text.contains(&0) {
        return Err(Error::EmbeddedNul);
    }
    Ok(())
}

/// An uncommitted composition, with positions and attributes in UTF-16 units.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Preedit {
    /// Entire current composition, bounded by [`MAX_TEXT`].
    pub text: Vec<u16>,
    /// Cursor offset; it must not split a surrogate pair.
    pub cursor: u32,
    /// One native display attribute per UTF-16 unit: 0 input, 1 target converted,
    /// 2 converted, 3 target not converted, 4 input error, 5 fixed converted.
    /// Both halves of a surrogate pair must carry the same value.
    pub attributes: Vec<u8>,
}
impl Preedit {
    /// Validate text, cursor and attribute bounds before requesting a native edit.
    pub fn validate(&self) -> Result<(), Error> {
        validate_text(&self.text)?;
        if !boundary(&self.text, self.cursor as usize) {
            return Err(Error::InvalidBoundary);
        }
        if self.attributes.len() != self.text.len()
            || self.attributes.iter().any(|a| *a > 5)
            || (1..self.text.len())
                .any(|i| !boundary(&self.text, i) && self.attributes[i - 1] != self.attributes[i])
        {
            return Err(Error::InvalidAttributes);
        }
        Ok(())
    }

    /// Map cursor and attributes to the editor's actual text. Only equivalent
    /// CRLF/CR/LF changes are accepted; replacement or truncation is an error.
    pub fn for_document(&self, actual: Vec<u16>) -> Result<Self, Error> {
        self.validate()?;
        validate_text(&actual)?;
        let (mut source, mut target) = (0, 0);
        let mut attributes = Vec::with_capacity(actual.len());
        let mut cursor = 0;
        while source < self.text.len() && target < actual.len() {
            let newline = matches!(self.text[source], 10 | 13);
            if !(if newline {
                matches!(actual[target], 10 | 13)
            } else {
                self.text[source] == actual[target]
            }) {
                return Err(Error::DocumentChanged);
            }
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
        if source != self.text.len() || target != actual.len() {
            return Err(Error::DocumentChanged);
        }
        let mapped = Self {
            text: actual,
            cursor,
            attributes,
        };
        mapped.validate()?;
        Ok(mapped)
    }
}

/// Native text operations. An outer owner/connection generation is required
/// when these operations cross a transport boundary.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Operation {
    /// Read a bounded context snapshot without modifying the document.
    Snapshot,
    /// Host-owned cleanup of exactly this composition, independent of client
    /// operation sequencing. Never expose an unscoped abort to a network peer.
    Abort {
        /// Exact composition to clean; it must still belong to the native lease.
        composition: u64,
    },
    /// Reserve a fresh composition in the currently focused context.
    Begin {
        /// Native focus/context epoch, not the keyboard epoch.
        context: u64,
        /// Strictly increasing ID within one native service lifetime.
        composition: u64,
    },
    /// Replace the owned uncommitted range and its display attributes.
    Update {
        /// Active composition ID.
        composition: u64,
        /// Strictly consecutive sequence beginning at one after Begin.
        serial: u64,
        /// Complete current preedit.
        preedit: Preedit,
    },
    /// Commit exactly once; an unknown result must not be retried.
    Commit {
        /// Active composition ID.
        composition: u64,
        /// Next consecutive sequence.
        serial: u64,
        /// Committed UTF-16 content.
        text: Vec<u16>,
    },
    /// Cancel the owned range without overwriting unrelated application edits.
    Cancel {
        /// Active composition ID.
        composition: u64,
        /// Next consecutive sequence.
        serial: u64,
    },
    /// One Unicode insertion for editors or selections without native composition.
    /// The transaction shares Begin's monotonically increasing identity domain.
    Insert {
        /// Focus/context epoch, including unsupported native-composition contexts.
        context: u64,
        /// Unique transaction ID. Unknown results must never be replayed.
        transaction: u64,
        /// Committed UTF-16 content.
        text: Vec<u16>,
    },
}
impl Operation {
    /// Validate scalar and text bounds. Ownership/order require [`crate::Transactions`].
    pub fn validate(&self) -> Result<(), Error> {
        match self {
            Self::Snapshot => Ok(()),
            Self::Insert {
                context,
                transaction,
                text,
            } => {
                identity(*context)?;
                identity(*transaction)?;
                validate_text(text)
            }
            Self::Abort { composition } => identity(*composition),
            Self::Begin {
                context,
                composition,
            } => {
                identity(*context)?;
                identity(*composition)
            }
            Self::Update {
                composition,
                serial,
                preedit,
            } => {
                identity(*composition)?;
                identity(*serial)?;
                preedit.validate()
            }
            Self::Commit {
                composition,
                serial,
                text,
            } => {
                identity(*composition)?;
                identity(*serial)?;
                validate_text(text)
            }
            Self::Cancel {
                composition,
                serial,
            } => {
                identity(*composition)?;
                identity(*serial)
            }
        }
    }
    /// Diagnostic projection that replaces user text with its UTF-16 length.
    pub fn diagnostic(&self) -> serde_json::Value {
        let mut value = serde_json::json!(self);
        match self {
            Self::Update { preedit, .. } => {
                value["preedit"]
                    .as_object_mut()
                    .expect("serialized preedit")
                    .remove("text");
                value["preedit"]["utf16_units"] = serde_json::json!(preedit.text.len());
            }
            Self::Commit { text, .. } | Self::Insert { text, .. } => {
                value
                    .as_object_mut()
                    .expect("serialized operation")
                    .remove("text");
                value["utf16_units"] = serde_json::json!(text.len());
            }
            _ => {}
        }
        value
    }
}
fn identity(value: u64) -> Result<(), Error> {
    if value == 0 {
        Err(Error::InvalidIdentity)
    } else {
        Ok(())
    }
}

/// Native editor context. Unavailable metadata does not clear composition
/// ownership: retain `composition` until native cleanup is confirmed.
#[derive(Debug, Default, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Context {
    /// Focus/context lifetime; distinct from keyboard and transport epochs.
    pub epoch: u64,
    /// Revision of this context's text/layout metadata.
    pub revision: u64,
    /// Opaque native editor window value, for diagnostics and native validation.
    /// This number never grants input authorization or constructs a tracked target.
    pub hwnd: u64,
    /// Whether the context permits an original native composition.
    pub supported: bool,
    /// Whether the adapter permits a one-shot Unicode insertion, independently
    /// of composition support (for example a legacy EDIT or selected range).
    pub can_insert: bool,
    /// The editor is read-only.
    pub read_only: bool,
    /// Protected input: no surrounding text, selection or caret may be published.
    pub sensitive: bool,
    /// The native context is transitory.
    pub transitory: bool,
    /// Native input-scope hints, at most 128 values.
    pub input_scopes: Vec<i32>,
    /// Bounded editor excerpt; never present for an unavailable/protected context.
    pub surrounding: Option<Surrounding>,
    /// Metadata-only diagnostic, at most 4096 UTF-8 bytes; never user text.
    pub detail: String,
    /// Absolute document UTF-16 selection as start and length, when known.
    pub selection: Option<[i32; 2]>,
    /// Physical native-screen rectangle. The host must bind it to current
    /// presentation geometry before using it as a client candidate anchor.
    pub caret: Option<[i32; 4]>,
    /// The editor clipped the caret range; do not claim exact positioning.
    pub clipped: bool,
    /// Composition whose owned range has not yet reached a confirmed terminal state.
    pub composition: Option<u64>,
    /// Most recently completed native composition, if any.
    pub terminal: Option<Terminal>,
}
impl Context {
    /// Validate bounded context metadata and protected-field redaction.
    pub fn validate(&self) -> Result<(), Error> {
        if self.detail.len() > 4096 || self.input_scopes.len() > 128 {
            return Err(Error::LimitExceeded);
        }
        if (self.supported || self.can_insert)
            && (self.epoch == 0 || self.hwnd == 0 || self.read_only || self.sensitive)
        {
            return Err(Error::InvalidContext);
        }
        if self.composition == Some(0) {
            return Err(Error::InvalidIdentity);
        }
        if let Some(terminal) = &self.terminal {
            terminal.validate()?;
        }
        if let Some([start, length]) = self.selection
            && (start < 0 || length < 0 || start.checked_add(length).is_none())
        {
            return Err(Error::InvalidBoundary);
        }
        if let Some([left, top, right, bottom]) = self.caret
            && (left > right || top > bottom)
        {
            return Err(Error::InvalidBoundary);
        }
        if self.sensitive && (self.selection.is_some() || self.caret.is_some()) {
            return Err(Error::InvalidContext);
        }
        if let Some(text) = &self.surrounding {
            if !(self.supported || self.can_insert) || self.sensitive {
                return Err(Error::InvalidContext);
            }
            text.validate()?;
        }
        Ok(())
    }
    /// Diagnostic projection that omits surrounding document text.
    pub fn diagnostic(&self) -> serde_json::Value {
        let mut value = serde_json::json!(self);
        value["surrounding"] = self.surrounding.as_ref().map_or(serde_json::Value::Null, |text| {
            serde_json::json!({"utf16_units":text.text.len(),"selection":text.selection,"composition":text.composition})
        });
        value
    }
}

/// Bounded UTF-16 document excerpt, with positions relative to the excerpt.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Surrounding {
    /// Original UTF-16 excerpt, at most [`MAX_TEXT`] units.
    pub text: Vec<u16>,
    /// Selection start and length inside the excerpt.
    pub selection: [u32; 2],
    /// Owned composition start and length inside the excerpt, when visible.
    pub composition: Option<[u32; 2]>,
}
impl Surrounding {
    /// Validate UTF-16 and every range, including checked addition.
    pub fn validate(&self) -> Result<(), Error> {
        validate_text(&self.text)?;
        for [start, length] in std::iter::once(self.selection).chain(self.composition) {
            let end = start.checked_add(length).ok_or(Error::InvalidBoundary)?;
            if !boundary(&self.text, start as usize) || !boundary(&self.text, end as usize) {
                return Err(Error::InvalidBoundary);
            }
        }
        Ok(())
    }
}

/// A confirmed terminal composition. The reason is diagnostic, not a failure code.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Terminal {
    /// Finished composition ID.
    pub composition: u64,
    /// Metadata-only reason, at most 256 UTF-8 bytes.
    pub reason: String,
}
impl Terminal {
    /// Validate identity and reason length.
    pub fn validate(&self) -> Result<(), Error> {
        identity(self.composition)?;
        if self.reason.len() > 256 {
            return Err(Error::LimitExceeded);
        }
        Ok(())
    }
}

/// Native operation result and actual context after that operation. A rejection
/// does not imply that the previous composition was cleaned up.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Reply {
    /// The requested operation completed successfully.
    pub accepted: bool,
    /// Exactly one typed failure when `accepted` is false; otherwise `None`.
    pub failure: Option<Failure>,
    /// Metadata-only diagnostic, at most 4096 UTF-8 bytes.
    pub detail: String,
    /// Actual post-operation context, including any still-owned composition.
    pub context: Context,
}
impl Default for Reply {
    fn default() -> Self {
        Self::accepted(Context::default())
    }
}
impl Reply {
    /// Construct a successful native result with the observed post-state.
    pub fn accepted(context: Context) -> Self {
        Self {
            accepted: true,
            failure: None,
            detail: String::new(),
            context,
        }
    }
    /// Construct a typed rejection while preserving native composition ownership.
    pub fn rejected(failure: Failure, context: Context) -> Self {
        Self {
            accepted: false,
            detail: failure.message.clone(),
            failure: Some(failure),
            context,
        }
    }
    /// Validate acceptance consistency and the contained context.
    pub fn validate(&self) -> Result<(), Error> {
        if self.accepted != self.failure.is_none() {
            return Err(Error::InvalidReply);
        }
        if self.detail.len() > 4096 {
            return Err(Error::LimitExceeded);
        }
        if let Some(failure) = &self.failure {
            failure.validate()?;
        }
        self.context.validate()
    }
    /// Diagnostic projection that omits document contents.
    pub fn diagnostic(&self) -> serde_json::Value {
        serde_json::json!({"accepted":self.accepted,"failure":self.failure,"detail":self.detail,"context":self.context.diagnostic()})
    }
}
