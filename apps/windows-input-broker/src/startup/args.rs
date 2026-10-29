use super::*;
use std::ffi::OsString;

pub(super) enum Role {
    Bootstrap,
    Owner,
}

pub(super) struct Args {
    pub nonce: String,
    pub parent: peer::ProcessIdentity,
    pub role: Role,
    pub coordinated: bool,
}

pub(super) fn arguments(values: impl IntoIterator<Item = OsString>) -> Result<Args> {
    let mut args = values.into_iter();
    let (mut nonce, mut role) = (None, None);
    let mut preparation = None;
    let (mut pid, mut created, mut image) = (None, None, None);
    while let Some(option) = args.next() {
        let value = args.next().context("broker option needs a value")?;
        match option.to_str() {
            Some("--nonce") if nonce.is_none() => {
                nonce = Some(
                    value
                        .into_string()
                        .map_err(|_| anyhow::anyhow!("nonce must be ASCII"))?,
                )
            }
            Some("--role") if role.is_none() => {
                role = Some(
                    value
                        .into_string()
                        .map_err(|_| anyhow::anyhow!("invalid role"))?,
                )
            }
            Some("--host-pid") if pid.is_none() => {
                pid = Some(value.to_str().context("invalid host PID")?.parse()?)
            }
            Some("--host-created") if created.is_none() => {
                created = Some(
                    value
                        .to_str()
                        .context("invalid host creation time")?
                        .parse()?,
                )
            }
            Some("--host-image") if image.is_none() => image = Some(PathBuf::from(value)),
            Some("--preparation") if preparation.is_none() => {
                preparation = Some(
                    value
                        .into_string()
                        .map_err(|_| anyhow::anyhow!("invalid preparation mode"))?,
                );
            }
            _ => anyhow::bail!("unknown or repeated private broker option"),
        }
    }
    let nonce: String = nonce.context("missing run nonce")?;
    transport::pipe_name(&nonce)?;
    nonce_bytes(&nonce)?;
    let parent = identity(pid, created, image)?;
    let role = match role.as_deref().context("missing private broker role")? {
        "bootstrap" => Role::Bootstrap,
        "owner" => Role::Owner,
        _ => anyhow::bail!("unknown private broker role"),
    };
    let coordinated = match preparation.as_deref() {
        None => false,
        Some("coordinated") if matches!(role, Role::Bootstrap) => true,
        _ => anyhow::bail!("preparation mode only applies to a coordinated bootstrap"),
    };
    Ok(Args {
        nonce,
        parent,
        role,
        coordinated,
    })
}

fn identity(
    pid: Option<u32>,
    created: Option<u64>,
    image: Option<PathBuf>,
) -> Result<peer::ProcessIdentity> {
    let identity = peer::ProcessIdentity {
        pid: pid.context("missing peer PID")?,
        created_100ns: created.context("missing peer creation time")?,
        image: image.context("missing peer image")?,
    };
    ensure!(
        identity.pid != 0 && identity.created_100ns != 0 && identity.image.is_absolute(),
        "invalid peer lifetime"
    );
    Ok(identity)
}

#[cfg(test)]
#[path = "args_tests.rs"]
mod tests;
