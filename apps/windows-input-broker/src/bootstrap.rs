//! Closed, unsequenced startup exchange. Never sent to the input actor.
use crate::{broker_peer as peer, broker_transport as transport};
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    ffi::{OsStr, OsString},
    future::Future,
    os::windows::ffi::OsStrExt,
    sync::Arc,
    time::Duration,
};

const VERSION: u32 = 1;
pub const PREPARATION: Duration = Duration::from_secs(15);
pub const HOST_ACTIVATION_MS: u64 = 140_000;
pub const BOOTSTRAP_PARK_MS: u64 = 155_000;

/// Shared monotonic milliseconds since this Windows boot; never wall-clock time.
pub fn tick_ms() -> u64 {
    // SAFETY: Reads the system-wide monotonic tick counter and has no side effects.
    unsafe { windows::Win32::System::SystemInformation::GetTickCount64() }
}

pub fn remaining_ticks(deadline: u64) -> Result<Duration> {
    let remaining = deadline.saturating_sub(tick_ms());
    ensure!(remaining != 0, "input startup deadline elapsed");
    Ok(Duration::from_millis(remaining))
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Attempt {
    pub version: u32,
    pub nonce: String,
    pub host: peer::ProcessIdentity,
    pub bootstrap: peer::ProcessIdentity,
}

impl Attempt {
    pub fn new(nonce: &str, host: &peer::Peer, bootstrap: &peer::Peer) -> Self {
        Self {
            version: VERSION,
            nonce: nonce.into(),
            host: host.identity().clone(),
            bootstrap: bootstrap.identity().clone(),
        }
    }

    pub fn with_owner(&self, owner: &peer::Peer) -> Owner {
        Owner {
            attempt: self.clone(),
            owner: owner.identity().clone(),
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Owner {
    pub attempt: Attempt,
    pub owner: peer::ProcessIdentity,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "kind", content = "data", deny_unknown_fields)]
pub enum HostFrame {
    StartOwner(Attempt),
    OwnerAdopted(Owner),
}

impl HostFrame {
    pub fn start(self, expected: &Attempt) -> Result<()> {
        ensure!(
            matches!(self, Self::StartOwner(attempt) if attempt == *expected),
            "expected exact StartOwner before child creation"
        );
        Ok(())
    }

    pub fn adopted(self, expected: &Owner) -> Result<()> {
        ensure!(
            matches!(self, Self::OwnerAdopted(owner) if owner == *expected),
            "expected exact OwnerAdopted after child creation"
        );
        Ok(())
    }
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "kind", content = "data", deny_unknown_fields)]
pub enum BootstrapFrame {
    OwnerCreated(Owner),
}

/// One absolute preparation deadline, retained across every record and handoff.
#[derive(Clone, Copy)]
pub struct Deadline(tokio::time::Instant);

impl Deadline {
    pub fn new() -> Self {
        Self(tokio::time::Instant::now() + PREPARATION)
    }

    pub fn until_tick(deadline: u64) -> Result<Self> {
        Ok(Self(
            tokio::time::Instant::now() + remaining_ticks(deadline)?,
        ))
    }

    pub fn remaining(self) -> Result<Duration> {
        let remaining = self
            .0
            .saturating_duration_since(tokio::time::Instant::now());
        ensure!(
            !remaining.is_zero(),
            "input owner preparation deadline elapsed"
        );
        Ok(remaining)
    }

    /// Watch authority and an optional candidate without polling. B is omitted
    /// once H has written adoption, because its normal exit is expected.
    pub async fn step<T>(
        self,
        work: impl Future<Output = Result<T>>,
        revoke: &transport::Event,
        authority: &Arc<peer::Peer>,
        candidate: Option<&Arc<peer::Peer>>,
    ) -> Result<T> {
        ensure!(
            !revoke.is_signaled()? && authority.is_alive()?,
            "startup authority ended"
        );
        if let Some(candidate) = candidate {
            ensure!(candidate.is_alive()?, "startup peer exited");
        }
        let remaining = self.remaining()?;
        tokio::select! {
            biased;
            result = revoke.wait(remaining) => {
                result?;
                anyhow::bail!("input owner startup revoked")
            }
            result = authority.clone().wait_for_exit() => {
                result?;
                anyhow::bail!("startup authority exited")
            }
            result = async {
                match candidate {
                    Some(candidate) => candidate.clone().wait_for_exit().await,
                    None => std::future::pending().await,
                }
            } => {
                result?;
                anyhow::bail!("startup peer exited")
            }
            result = tokio::time::timeout_at(self.0, work) => {
                result.map_err(|_| anyhow::anyhow!("input owner preparation deadline elapsed"))?
            }
        }
    }
}

/// An irreversible abort fence; successful transfer is the only disarm path.
pub struct RevokeOnDrop {
    event: transport::Event,
    armed: bool,
}

impl RevokeOnDrop {
    pub fn new(event: transport::Event) -> Self {
        Self { event, armed: true }
    }
    pub fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for RevokeOnDrop {
    fn drop(&mut self) {
        if self.armed {
            let _ = self.event.signal();
        }
    }
}

#[cfg(test)]
#[path = "bootstrap/tests.rs"]
mod tests;

pub fn command_line(arguments: &[OsString]) -> Result<Vec<u16>> {
    let mut output = Vec::new();
    for (index, argument) in arguments.iter().enumerate() {
        if index != 0 {
            output.push(b' ' as u16);
        }
        quote(argument, &mut output)?;
    }
    output.push(0);
    Ok(output)
}

fn quote(argument: &OsStr, output: &mut Vec<u16>) -> Result<()> {
    output.push(b'"' as u16);
    let mut slashes = 0;
    for unit in argument.encode_wide() {
        ensure!(unit != 0, "launch argument contains NUL");
        if unit == b'\\' as u16 {
            slashes += 1;
            continue;
        }
        if unit == b'"' as u16 {
            output.extend(std::iter::repeat_n(b'\\' as u16, slashes * 2 + 1));
        } else {
            output.extend(std::iter::repeat_n(b'\\' as u16, slashes));
        }
        slashes = 0;
        output.push(unit);
    }
    output.extend(std::iter::repeat_n(b'\\' as u16, slashes * 2));
    output.push(b'"' as u16);
    Ok(())
}
