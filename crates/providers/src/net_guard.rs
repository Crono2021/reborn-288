//! Network guard against SSRF.
//!
//! Download URLs come from third parties (debrid APIs, indexers, users), so
//! they must not be able to make the worker or coordinator talk to internal
//! services (router admin pages, cloud metadata endpoints, localhost APIs).
//!
//! The guard is enforced at three points:
//! 1. URL validation (scheme, credentials in URL, IP literals),
//! 2. DNS resolution (every resolved address must be public),
//! 3. every redirect hop (same checks, limited count, no HTTPS→HTTP).

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use url::Url;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NetPolicy {
    /// Allow `http://` (only for tests/explicit local setups).
    pub allow_http: bool,
    /// Allow loopback / private / link-local destinations.
    pub allow_private: bool,
}

impl NetPolicy {
    /// Production default: HTTPS only, public addresses only.
    pub const STRICT: NetPolicy = NetPolicy {
        allow_http: false,
        allow_private: false,
    };
    /// For tests against local mock servers.
    pub const LOCAL_TESTING: NetPolicy = NetPolicy {
        allow_http: true,
        allow_private: true,
    };
}

/// True for addresses that are safe to contact from a user's machine.
pub fn is_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_public_v4(v4),
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_public_v4(v4);
            }
            let seg0 = v6.segments()[0];
            !(v6.is_unspecified()
                || v6.is_loopback()
                || v6.is_multicast()
                || (seg0 & 0xfe00) == 0xfc00 // unique local fc00::/7
                || (seg0 & 0xffc0) == 0xfe80 // link local fe80::/10
                || (seg0 & 0xffc0) == 0xfec0 // site local (deprecated)
                || seg0 == 0x2001 && v6.segments()[1] == 0x0db8 // documentation
                || v6.segments()[..6] == [0, 0, 0, 0, 0, 0] // IPv4-compatible
                || seg0 == 0x0064 && v6.segments()[1] == 0xff9b) // NAT64 (could reach v4 private)
        }
    }
}

fn is_public_v4(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    !(ip.is_unspecified()
        || ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local() // 169.254/16 incl. cloud metadata
        || ip.is_broadcast()
        || ip.is_multicast()
        || ip.is_documentation()
        || o[0] == 0
        || (o[0] == 100 && (o[1] & 0xc0) == 64) // CGNAT 100.64/10
        || (o[0] == 192 && o[1] == 0 && o[2] == 0) // IETF protocol assignments
        || (o[0] == 198 && (o[1] & 0xfe) == 18) // benchmarking 198.18/15
        || o[0] >= 240) // reserved
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum GuardError {
    #[error("URL scheme '{0}' is not allowed")]
    Scheme(String),
    #[error("URLs with embedded credentials are not allowed")]
    Credentials,
    #[error("destination address is not public")]
    PrivateAddress,
    #[error("URL has no host")]
    NoHost,
    #[error("redirect from HTTPS to HTTP is not allowed")]
    Downgrade,
}

pub fn check_url(url: &Url, policy: NetPolicy) -> Result<(), GuardError> {
    match url.scheme() {
        "https" => {}
        "http" if policy.allow_http => {}
        s => return Err(GuardError::Scheme(s.to_string())),
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(GuardError::Credentials);
    }
    let host = url.host().ok_or(GuardError::NoHost)?;
    if !policy.allow_private {
        match host {
            url::Host::Ipv4(ip) if !is_public_v4(ip) => return Err(GuardError::PrivateAddress),
            url::Host::Ipv6(ip) if !is_public_ip(IpAddr::V6(ip)) => {
                return Err(GuardError::PrivateAddress);
            }
            url::Host::Domain(d)
                if d.eq_ignore_ascii_case("localhost") || d.ends_with(".localhost") =>
            {
                return Err(GuardError::PrivateAddress);
            }
            _ => {}
        }
    }
    Ok(())
}

/// DNS resolver that drops non-public addresses (prevents DNS rebinding to
/// internal hosts, since the check happens on the addresses actually used).
#[derive(Clone)]
pub struct GuardedResolver {
    pub policy: NetPolicy,
}

impl reqwest::dns::Resolve for GuardedResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let policy = self.policy;
        let host = name.as_str().to_string();
        Box::pin(async move {
            let addrs: Vec<SocketAddr> =
                tokio::net::lookup_host((host.as_str(), 0)).await?.collect();
            let allowed: Vec<SocketAddr> = addrs
                .into_iter()
                .filter(|a| policy.allow_private || is_public_ip(a.ip()))
                .collect();
            if allowed.is_empty() {
                return Err(Box::new(GuardError::PrivateAddress)
                    as Box<dyn std::error::Error + Send + Sync>);
            }
            Ok(Box::new(allowed.into_iter()) as reqwest::dns::Addrs)
        })
    }
}

/// Redirect policy applying [`check_url`] to every hop, max 5 hops, and
/// forbidding HTTPS→HTTP downgrades.
pub fn redirect_policy(policy: NetPolicy) -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(move |attempt| {
        if attempt.previous().len() >= 5 {
            return attempt.error("too many redirects");
        }
        let downgrade = attempt
            .previous()
            .last()
            .is_some_and(|p| p.scheme() == "https")
            && attempt.url().scheme() == "http";
        if downgrade {
            return attempt.error(GuardError::Downgrade);
        }
        match check_url(attempt.url(), policy) {
            Ok(()) => attempt.follow(),
            Err(e) => attempt.error(e),
        }
    })
}

/// A reqwest client with TLS validation, guarded DNS and redirects.
pub fn guarded_client(
    policy: NetPolicy,
    user_agent: &str,
) -> Result<reqwest::Client, reqwest::Error> {
    let tls = reborn_core::tls::client_config(None).expect("TLS config");
    build_guarded_client(policy, user_agent, tls)
}

/// Like [`guarded_client`], for clients that download file data: on CPUs
/// without hardware AES it offers no TLS 1.3 AES-GCM suite (see
/// [`reborn_core::tls::bulk_client_config`]). There is no automatic fallback
/// here: a TLS 1.3 server without ChaCha20-Poly1305 needs
/// `REBORN_TLS_KEEP_AES=1`.
pub fn guarded_bulk_client(
    policy: NetPolicy,
    user_agent: &str,
) -> Result<reqwest::Client, reqwest::Error> {
    let tls = reborn_core::tls::bulk_client_config(None).expect("TLS config");
    build_guarded_client(policy, user_agent, tls)
}

fn build_guarded_client(
    policy: NetPolicy,
    user_agent: &str,
    tls: Arc<reborn_core::tls::ClientConfig>,
) -> Result<reqwest::Client, reqwest::Error> {
    reborn_core::tls::install_default_provider();
    reqwest::Client::builder()
        .user_agent(user_agent)
        .tls_backend_preconfigured(Arc::unwrap_or_clone(tls))
        .dns_resolver(GuardedResolver { policy })
        .redirect(redirect_policy(policy))
        .https_only(!policy.allow_http)
        .no_proxy()
        .connect_timeout(std::time::Duration::from_secs(20))
        .read_timeout(std::time::Duration::from_secs(60))
        .build()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_addresses() {
        for bad in [
            "127.0.0.1",
            "10.1.2.3",
            "172.16.0.1",
            "192.168.1.1",
            "169.254.169.254",
            "0.0.0.0",
            "100.64.0.1",
            "::1",
            "fe80::1",
            "fd00::1",
            "::ffff:127.0.0.1",
            "::ffff:192.168.0.1",
            "64:ff9b::a00:1",
            "255.255.255.255",
        ] {
            assert!(!is_public_ip(bad.parse().unwrap()), "{bad} must be blocked");
        }
        for good in ["1.1.1.1", "93.184.216.34", "2606:4700:4700::1111"] {
            assert!(
                is_public_ip(good.parse().unwrap()),
                "{good} must be allowed"
            );
        }
    }

    #[test]
    fn checks_urls() {
        let s = NetPolicy::STRICT;
        let u = |x: &str| Url::parse(x).unwrap();
        assert!(check_url(&u("https://example.com/a"), s).is_ok());
        assert_eq!(
            check_url(&u("http://example.com/a"), s),
            Err(GuardError::Scheme("http".into()))
        );
        assert_eq!(
            check_url(&u("file:///etc/passwd"), s),
            Err(GuardError::Scheme("file".into()))
        );
        assert_eq!(
            check_url(&u("https://127.0.0.1/"), s),
            Err(GuardError::PrivateAddress)
        );
        assert_eq!(
            check_url(&u("https://[::1]/"), s),
            Err(GuardError::PrivateAddress)
        );
        assert_eq!(
            check_url(&u("https://localhost/"), s),
            Err(GuardError::PrivateAddress)
        );
        assert_eq!(
            check_url(&u("https://169.254.169.254/latest"), s),
            Err(GuardError::PrivateAddress)
        );
        assert_eq!(
            check_url(&u("https://user:pw@example.com/"), s),
            Err(GuardError::Credentials)
        );
        // decimal / hex IP encodings are normalized by the URL parser
        assert_eq!(
            check_url(&u("https://2130706433/"), s),
            Err(GuardError::PrivateAddress)
        );
        assert_eq!(
            check_url(&u("https://0x7f000001/"), s),
            Err(GuardError::PrivateAddress)
        );
        assert!(check_url(&u("http://127.0.0.1:8080/"), NetPolicy::LOCAL_TESTING).is_ok());
    }
}
