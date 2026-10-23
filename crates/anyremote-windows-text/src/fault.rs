//! Private HRESULTs carry domain errors through TSF's COM callback boundary.
use anyremote_text::{Failure, FailureKind};
use windows::core::{Error, HRESULT};

const KINDS: [FailureKind; 13] = [
    FailureKind::InvalidRequest,
    FailureKind::StaleContext,
    FailureKind::StaleComposition,
    FailureKind::Sequence,
    FailureKind::Busy,
    FailureKind::Unavailable,
    FailureKind::ReadOnly,
    FailureKind::Sensitive,
    FailureKind::FocusLost,
    FailureKind::Cancelled,
    FailureKind::OutcomeUnknown,
    FailureKind::CleanupPending,
    FailureKind::Native { hresult: None },
];
const BASE: u32 = 0x8004_a200;

pub(crate) fn error(kind: FailureKind, message: impl Into<String>) -> Error {
    let code = match kind {
        FailureKind::Native {
            hresult: Some(code),
        } => code,
        _ => (BASE + KINDS.iter().position(|value| *value == kind).unwrap_or(12) as u32) as i32,
    };
    Error::new(HRESULT(code), message.into())
}
pub(crate) fn model(error: anyremote_text::Error) -> Error {
    self::error(error.into(), error.to_string())
}
pub(crate) fn classify(error: &Error) -> Failure {
    let index = (error.code().0 as u32).wrapping_sub(BASE) as usize;
    let kind = KINDS.get(index).copied().unwrap_or(FailureKind::Native {
        hresult: Some(error.code().0),
    });
    Failure::new(kind, error.to_string())
}
pub(crate) fn classify_any(error: &anyhow::Error) -> Failure {
    if let Some(native) = error.downcast_ref::<Error>() {
        return classify(native);
    }
    if let Some(model) = error.downcast_ref::<anyremote_text::Error>() {
        return (*model).into();
    }
    Failure::new(FailureKind::Native { hresult: None }, format!("{error:#}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn preserves_domain_and_native_codes() {
        for kind in KINDS {
            assert_eq!(classify(&error(kind, "test")).kind, kind);
        }
        let denied = Error::from_hresult(HRESULT(0x8007_0005u32 as i32));
        assert_eq!(
            classify(&denied).kind,
            FailureKind::Native {
                hresult: Some(denied.code().0)
            }
        );
    }
}
