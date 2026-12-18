use crate::{Authorized, Prepared, Reject, Result};

/// Configured locally, never supplied by the peer being authorized.
#[derive(Clone, Debug)]
pub struct OriginRule {
    pub origin: String,
    pub rp_id: String,
    /// Explicit development-only exception for canonical http://localhost:port.
    pub allow_http_localhost: bool,
}

enum PolicyMode {
    AllowList(Vec<OriginRule>),
    InteractiveHttps { allow_http_localhost: bool },
}

/// Local relying-party admission checked before opening the local consent prompt.
/// Public suffixes are rejected using the bundled PSL, including private suffixes.
pub struct Policy(PolicyMode);

impl Policy {
    pub fn new(rules: Vec<OriginRule>) -> Result<Self> {
        if rules.len() > 64 {
            return Err(Reject::Invalid);
        }
        for rule in &rules {
            validate_origin(&rule.origin, &rule.rp_id, rule.allow_http_localhost)?;
        }
        Ok(Self(PolicyMode::AllowList(rules)))
    }

    /// Interactive consent-gated policy for general HTTPS WebAuthn ceremonies
    /// (plus canonical `localhost` origins when enabled). Every permitted request
    /// still requires explicit per-operation local user consent.
    pub fn interactive_https(allow_http_localhost: bool) -> Self {
        Self(PolicyMode::InteractiveHttps {
            allow_http_localhost,
        })
    }

    /// Read-only policy decision before asking for user consent. This is not a
    /// consent grant and does not consume or execute the request.
    pub fn permits(&self, request: &Prepared) -> bool {
        match &self.0 {
            PolicyMode::AllowList(rules) => rules.iter().any(|rule| {
                rule.origin == request.summary().origin && rule.rp_id == request.summary().rp_id
            }),
            PolicyMode::InteractiveHttps {
                allow_http_localhost,
            } => validate_interactive_origin(
                &request.summary().origin,
                &request.summary().rp_id,
                *allow_http_localhost,
            )
            .is_ok(),
        }
    }
}

/// The caller must obtain this decision from its trusted local consent surface,
/// bound to the same still-live session grant and operation. Never deserialize it
/// from a remote request as though it were local user authorization.
pub enum Consent {
    AllowOnce { request_sha256: [u8; 32] },
    Reject,
}

fn valid_registrable_rp(rp: &str) -> bool {
    !rp.split('.').any(|label| {
        label.is_empty()
            || label.len() > 63
            || label.starts_with('-')
            || label.ends_with('-')
            || !label
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    }) && psl::domain_str(rp).is_some()
}

fn parse_canonical_domain_origin(origin: &str, rp: &str) -> Result<(url::Url, String)> {
    let parsed = url::Url::parse(origin).map_err(|_| Reject::Invalid)?;
    let Some(url::Host::Domain(host)) = parsed.host() else {
        return Err(Reject::Unsupported);
    };
    let host = host.to_owned();
    if parsed.origin().ascii_serialization() != origin
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || origin.len() > 2048
        || rp.len() > 253
        || rp.is_empty()
    {
        return Err(Reject::Invalid);
    }
    if !rp.is_ascii() {
        return Err(Reject::Unsupported);
    }
    Ok((parsed, host))
}

pub(crate) fn validate_origin(origin: &str, rp: &str, allow_http_localhost: bool) -> Result<()> {
    let (parsed, host) = parse_canonical_domain_origin(origin, rp)?;
    // Exact host is intentionally narrower than WebAuthn's suffix-RP rule for static rules.
    if host != rp {
        return Err(Reject::Unsupported);
    }
    if host == "localhost" {
        if parsed.scheme() == "https" || (parsed.scheme() == "http" && allow_http_localhost) {
            return Ok(());
        }
        return Err(Reject::Denied);
    }
    if parsed.scheme() != "https" || !valid_registrable_rp(rp) {
        return Err(Reject::Denied);
    }
    Ok(())
}

pub(crate) fn validate_interactive_origin(
    origin: &str,
    rp: &str,
    allow_http_localhost: bool,
) -> Result<()> {
    let (parsed, host) = parse_canonical_domain_origin(origin, rp)?;
    if host == "localhost" {
        if rp != "localhost" {
            return Err(Reject::Unsupported);
        }
        if parsed.scheme() == "https" || (parsed.scheme() == "http" && allow_http_localhost) {
            return Ok(());
        }
        return Err(Reject::Denied);
    }
    if parsed.scheme() != "https" || !valid_registrable_rp(rp) {
        return Err(Reject::Denied);
    }
    let same_or_subdomain = host == rp
        || (host
            .strip_suffix(rp)
            .is_some_and(|prefix| prefix.ends_with('.'))
            && valid_registrable_rp(&host)
            && psl::domain_str(&host) == psl::domain_str(rp));
    if !same_or_subdomain {
        return Err(Reject::Denied);
    }
    Ok(())
}

impl Prepared {
    pub fn authorize(self, policy: &Policy, consent: Consent) -> Result<Authorized> {
        let Consent::AllowOnce { request_sha256 } = consent else {
            return Err(Reject::Cancelled);
        };
        if request_sha256 != self.summary().request_sha256 {
            return Err(Reject::Denied);
        }
        if !policy.permits(&self) {
            return Err(Reject::Denied);
        }
        Ok(Authorized(self))
    }
}
