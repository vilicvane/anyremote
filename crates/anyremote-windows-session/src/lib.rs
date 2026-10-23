//! Windows logon lifetime identity and event-driven session facts.
//!
//! Session IDs are reusable. [`SessionIdentity`] additionally binds the user SID,
//! authentication LUID and logon time. On Windows, `Session` validates this
//! identity before requests. Neither observation nor a native request grants
//! remote control. Applications own authorization, input cleanup, display policy
//! and recovery journals.
//!
//! Native queries, opening an observer, process creation and session requests can
//! block in Windows RPC; execute them outside latency-sensitive input actors.
//! Request success is not completion: confirm console/lock state with observation.
//! No destructor locks, unlocks, connects, disconnects or terminates a user process.

mod model;
pub use model::*;

#[cfg(windows)]
mod error;
#[cfg(windows)]
mod native;
#[cfg(windows)]
mod observer;
#[cfg(windows)]
mod process;
#[cfg(windows)]
mod process_lifetime;
#[cfg(windows)]
mod session;

#[cfg(windows)]
pub use error::Error;
#[cfg(windows)]
pub use observer::SessionObserver;
#[cfg(windows)]
pub use process::{LaunchOptions, Process, TokenPolicy};
#[cfg(windows)]
pub use process_lifetime::ProcessLifetime;
#[cfg(windows)]
pub use session::{Session, current_session_id, enumerate, query};
