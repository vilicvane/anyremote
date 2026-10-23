//! Bounded, transport-independent text composition transactions.
//!
//! Context epochs identify an editor's native focus/context lifetime. They are
//! independent of keyboard epochs and connection or attachment identities. The
//! caller supplies those authorization boundaries and a fresh outer generation
//! whenever it opens a new native text service.
//!
//! All positions count UTF-16 code units. Validation never edits a document;
//! [`Transactions`] advances only when the native implementation confirms the
//! corresponding edit. A timeout with an unknown result must not replay text.
#![forbid(unsafe_code)]
#![doc = include_str!("../README.md")]

mod error;
mod model;
mod transactions;

pub use error::{Error, Failure, FailureKind};
pub use model::{
    Context, MAX_TEXT, Operation, Preedit, Reply, Surrounding, Terminal, boundary,
    text_store_newlines, validate_text,
};
pub use transactions::Transactions;
