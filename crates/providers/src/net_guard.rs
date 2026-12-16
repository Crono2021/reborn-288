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
//!
//! Clients default to `.no_proxy()` and never read ambient `HTTP_PROXY` /
//! `HTTPS_PROXY` / `ALL_PROXY` environment variables. Callers that opt in to an
//! explicit user-configured [`ProxyConfig`] route all traffic exclusively
//! through that proxy (no fallback to direct connections if the proxy or VPN
//! tunnel drops) while keeping URL validation, HTTPS-only enforcement, and
//! redirect checks intact.

use reborn_core::Secret;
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
    #[error("invalid proxy configuration: {0}")]
    InvalidProxy(String),
}

/// Explicit outbound proxy for HTTP(S) clients (`socks5h://`, `socks5://`,
/// `http://`, `https://`).
///
/// Credentials are kept separate from the URL so they never land in config
/// files or logs. Because `reqwest::Proxy::all` never falls back to a direct
/// connection, pointing this at a VPN-only proxy (such as Mullvad's internal
/// WireGuard SOCKS5 proxy at `socks5h://10.64.0.1:1080`) acts as a fail-closed
/// kill-switch if the tunnel drops.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProxyConfig {
    /// Proxy URL without embedded credentials (e.g. `socks5h://10.64.0.1:1080`,
    /// `http://127.0.0.1:8080`, `https://proxy.example:443`).
    pub url: String,
    pub username: Option<String>,
    pub password: Option<Secret>,
}

/// Validates an explicit proxy URL (`socks5h://`, `socks5://`, `http://`, or
/// `https://`, without embedded credentials, query, fragment, or path).
pub fn validate_proxy_url(raw: &str) -> Result<Url, GuardError> {
    let bad = |msg: &str| GuardError::InvalidProxy(msg.to_string());
    if raw.is_empty() || raw.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(bad("proxy URL must not be empty or contain whitespace"));
    }
    let url = Url::parse(raw).map_err(|_| bad("malformed proxy URL"))?;
    match url.scheme() {
        "socks5h" | "socks5" | "http" | "https" => {}
        s => {
            return Err(GuardError::InvalidProxy(format!(
                "unsupported proxy scheme '{s}' (use socks5h, socks5, http or https)"
            )));
        }
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(bad(
            "proxy URL must not contain embedded credentials; configure username and password separately",
        ));
    }
    if url.host().is_none() {
        return Err(bad("proxy URL must have a host"));
    }
    if url.port() == Some(0) {
        return Err(bad("proxy port must be between 1 and 65535"));
    }
    if url.query().is_some() || url.fragment().is_some() || !matches!(url.path(), "" | "/") {
        return Err(bad("proxy URL must not contain a path, query or fragment"));
    }
    Ok(url)
}

impl ProxyConfig {
    pub fn validate(&self) -> Result<Url, GuardError> {
        let url = validate_proxy_url(&self.url)?;
        if let Some(user) = &self.username
            && (user.is_empty() || user.chars().any(char::is_control))
        {
            return Err(GuardError::InvalidProxy(
                "proxy username must not be empty or contain control characters".into(),
            ));
        }
        if let Some(pass) = &self.password {
            if pass.expose().chars().any(char::is_control) {
                return Err(GuardError::InvalidProxy(
                    "proxy password must not contain control characters".into(),
                ));
            }
            if !pass.is_empty() && self.username.is_none() {
                return Err(GuardError::InvalidProxy(
                    "proxy password requires a username".into(),
                ));
            }
        }
        Ok(url)
    }

    /// Safe display form (`scheme://host[:port]`) without credentials.
    pub fn display_url(&self) -> Option<String> {
        let url = validate_proxy_url(&self.url).ok()?;
        let host = url.host_str()?;
        Some(match url.port() {
            Some(p) => format!("{}://{host}:{p}", url.scheme()),
            None => format!("{}://{host}", url.scheme()),
        })
    }

    fn to_reqwest_proxy(&self) -> Result<(reqwest::Proxy, String), ClientBuildError> {
        let url = self.validate()?;
        let proxy_host = url
            .host_str()
            .ok_or_else(|| GuardError::InvalidProxy("proxy URL must have a host".into()))?
            .trim_matches(['[', ']'])
            .to_ascii_lowercase();
        let mut proxy = reqwest::Proxy::all(url.as_str())?;
        if let Some(user) = &self.username {
            let pass = self.password.as_ref().map(|s| s.expose()).unwrap_or("");
            proxy = proxy.basic_auth(user, pass);
        }
        Ok((proxy, proxy_host))
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ClientBuildError {
    #[error(transparent)]
    Guard(#[from] GuardError),
    #[error("HTTP client error: {0}")]
    Http(#[from] reqwest::Error),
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
        resolve_guarded(name, self.policy, None)
    }
}

/// Internal resolver used when an explicit [`ProxyConfig`] is configured: allows
/// connecting to the user's own proxy host (e.g. `localhost` or a Mullvad
/// WireGuard relay resolving to `10.124.x.x`) while still filtering every other
/// hostname through [`is_public_ip`].
#[derive(Clone)]
struct ProxyGuardedResolver {
    policy: NetPolicy,
    allowed_proxy_host: Option<String>,
}

impl reqwest::dns::Resolve for ProxyGuardedResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        resolve_guarded(name, self.policy, self.allowed_proxy_host.clone())
    }
}

fn resolve_guarded(
    name: reqwest::dns::Name,
    policy: NetPolicy,
    allowed_proxy_host: Option<String>,
) -> reqwest::dns::Resolving {
    let host = name.as_str().to_string();
    Box::pin(async move {
        let is_proxy_host = allowed_proxy_host
            .as_deref()
            .is_some_and(|p| p.eq_ignore_ascii_case(host.trim_matches(['[', ']'])));
        let addrs: Vec<SocketAddr> = tokio::net::lookup_host((host.as_str(), 0)).await?.collect();
        let allowed: Vec<SocketAddr> = addrs
            .into_iter()
            .filter(|a| policy.allow_private || is_proxy_host || is_public_ip(a.ip()))
            .collect();
        if allowed.is_empty() {
            return Err(
                Box::new(GuardError::PrivateAddress) as Box<dyn std::error::Error + Send + Sync>
            );
        }
        Ok(Box::new(allowed.into_iter()) as reqwest::dns::Addrs)
    })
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

/// Like [`guarded_client`], with an optional explicit outbound [`ProxyConfig`].
pub fn guarded_client_with_proxy(
    policy: NetPolicy,
    user_agent: &str,
    proxy: Option<&ProxyConfig>,
) -> Result<reqwest::Client, ClientBuildError> {
    let tls = reborn_core::tls::client_config(None).expect("TLS config");
    build_guarded_client_with_proxy(policy, user_agent, tls, proxy)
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

/// Like [`guarded_bulk_client`], with an optional explicit outbound [`ProxyConfig`].
pub fn guarded_bulk_client_with_proxy(
    policy: NetPolicy,
    user_agent: &str,
    proxy: Option<&ProxyConfig>,
) -> Result<reqwest::Client, ClientBuildError> {
    let tls = reborn_core::tls::bulk_client_config(None).expect("TLS config");
    build_guarded_client_with_proxy(policy, user_agent, tls, proxy)
}

fn build_guarded_client(
    policy: NetPolicy,
    user_agent: &str,
    tls: Arc<reborn_core::tls::ClientConfig>,
) -> Result<reqwest::Client, reqwest::Error> {
    match build_guarded_client_with_proxy(policy, user_agent, tls, None) {
        Ok(client) => Ok(client),
        Err(ClientBuildError::Http(e)) => Err(e),
        Err(ClientBuildError::Guard(_)) => unreachable!("no proxy supplied"),
    }
}

fn build_guarded_client_with_proxy(
    policy: NetPolicy,
    user_agent: &str,
    tls: Arc<reborn_core::tls::ClientConfig>,
    proxy: Option<&ProxyConfig>,
) -> Result<reqwest::Client, ClientBuildError> {
    reborn_core::tls::install_default_provider();
    let explicit = proxy.map(ProxyConfig::to_reqwest_proxy).transpose()?;
    let (reqwest_proxy, allowed_proxy_host) = match explicit {
        Some((p, host)) => (Some(p), Some(host)),
        None => (None, None),
    };
    let mut builder = reqwest::Client::builder()
        .user_agent(user_agent)
        .tls_backend_preconfigured(Arc::unwrap_or_clone(tls))
        .dns_resolver(ProxyGuardedResolver {
            policy,
            allowed_proxy_host,
        })
        .redirect(redirect_policy(policy))
        .https_only(!policy.allow_http)
        .no_proxy()
        .connect_timeout(std::time::Duration::from_secs(20))
        .read_timeout(std::time::Duration::from_secs(60));
    if let Some(p) = reqwest_proxy {
        builder = builder.proxy(p);
    }
    Ok(builder.build()?)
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

    #[test]
    fn validates_proxy_urls_and_redacts_password() {
        for good in [
            "socks5h://10.64.0.1:1080",
            "socks5://127.0.0.1:1080",
            "http://localhost:8080",
            "https://proxy.example:443",
            "socks5h://es-mad-wg-socks5-101.relays.mullvad.net:1080",
        ] {
            assert!(validate_proxy_url(good).is_ok(), "{good} must be accepted");
        }
        for bad in [
            "",
            "ftp://127.0.0.1:21",
            "socks4://127.0.0.1:1080",
            "http://user:secret@127.0.0.1:8080",
            "socks5h://user@10.64.0.1:1080",
            "http://127.0.0.1:0",
            "http://127.0.0.1:8080/path",
            "http://127.0.0.1:8080?x=1",
            "http://127.0.0.1:8080#frag",
            " socks5h://10.64.0.1:1080",
        ] {
            assert!(validate_proxy_url(bad).is_err(), "{bad} must be rejected");
        }

        let no_user = ProxyConfig {
            url: "socks5h://10.64.0.1:1080".into(),
            username: None,
            password: Some(Secret::new("pw")),
        };
        assert!(no_user.validate().is_err());

        let with_auth = ProxyConfig {
            url: "socks5h://10.64.0.1:1080".into(),
            username: Some("alice".into()),
            password: Some(Secret::new("top-secret-proxy-pass")),
        };
        assert!(with_auth.validate().is_ok());
        assert_eq!(
            with_auth.display_url().as_deref(),
            Some("socks5h://10.64.0.1:1080")
        );
        let dbg = format!("{with_auth:?}");
        assert!(!dbg.contains("top-secret-proxy-pass"), "{dbg}");
    }

    async fn start_mock_http_target() -> (
        SocketAddr,
        Arc<std::sync::atomic::AtomicUsize>,
        tokio::task::JoinHandle<()>,
    ) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hits_c = Arc::clone(&hits);
        let task = tokio::spawn(async move {
            while let Ok((mut s, _)) = listener.accept().await {
                hits_c.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let mut buf = [0u8; 2048];
                let _ = s.read(&mut buf).await;
                let _ = s
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                    )
                    .await;
            }
        });
        (addr, hits, task)
    }

    async fn start_mock_socks5(
        expected_auth: Option<(String, String)>,
    ) -> (
        SocketAddr,
        Arc<std::sync::atomic::AtomicUsize>,
        tokio::task::JoinHandle<()>,
    ) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hits_c = Arc::clone(&hits);
        let task = tokio::spawn(async move {
            while let Ok((mut client, _)) = listener.accept().await {
                let hits_c = Arc::clone(&hits_c);
                let expected_auth = expected_auth.clone();
                tokio::spawn(async move {
                    let mut hdr = [0u8; 2];
                    if client.read_exact(&mut hdr).await.is_err() || hdr[0] != 5 {
                        return;
                    }
                    let mut methods = vec![0u8; hdr[1] as usize];
                    if client.read_exact(&mut methods).await.is_err() {
                        return;
                    }
                    if let Some((exp_u, exp_p)) = expected_auth {
                        if !methods.contains(&0x02) {
                            let _ = client.write_all(&[5, 0xff]).await;
                            return;
                        }
                        let _ = client.write_all(&[5, 0x02]).await;
                        let mut ver_ulen = [0u8; 2];
                        if client.read_exact(&mut ver_ulen).await.is_err() || ver_ulen[0] != 1 {
                            return;
                        }
                        let mut u = vec![0u8; ver_ulen[1] as usize];
                        if client.read_exact(&mut u).await.is_err() {
                            return;
                        }
                        let mut plen = [0u8; 1];
                        if client.read_exact(&mut plen).await.is_err() {
                            return;
                        }
                        let mut p = vec![0u8; plen[0] as usize];
                        if client.read_exact(&mut p).await.is_err() {
                            return;
                        }
                        if u != exp_u.as_bytes() || p != exp_p.as_bytes() {
                            let _ = client.write_all(&[1, 1]).await;
                            return;
                        }
                        let _ = client.write_all(&[1, 0]).await;
                    } else {
                        let _ = client.write_all(&[5, 0x00]).await;
                    }

                    let mut req = [0u8; 4];
                    if client.read_exact(&mut req).await.is_err() || req[0] != 5 || req[1] != 1 {
                        return;
                    }
                    let dest = match req[3] {
                        1 => {
                            let mut ip = [0u8; 4];
                            if client.read_exact(&mut ip).await.is_err() {
                                return;
                            }
                            let mut port = [0u8; 2];
                            if client.read_exact(&mut port).await.is_err() {
                                return;
                            }
                            format!("{}:{}", Ipv4Addr::from(ip), u16::from_be_bytes(port))
                        }
                        3 => {
                            let mut len = [0u8; 1];
                            if client.read_exact(&mut len).await.is_err() {
                                return;
                            }
                            let mut dom = vec![0u8; len[0] as usize];
                            if client.read_exact(&mut dom).await.is_err() {
                                return;
                            }
                            let mut port = [0u8; 2];
                            if client.read_exact(&mut port).await.is_err() {
                                return;
                            }
                            let host = String::from_utf8_lossy(&dom);
                            format!("{host}:{}", u16::from_be_bytes(port))
                        }
                        _ => return,
                    };
                    let Ok(mut upstream) = tokio::net::TcpStream::connect(&dest).await else {
                        let _ = client.write_all(&[5, 4, 0, 1, 0, 0, 0, 0, 0, 0]).await;
                        return;
                    };
                    hits_c.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    if client
                        .write_all(&[5, 0, 0, 1, 127, 0, 0, 1, 0, 0])
                        .await
                        .is_err()
                    {
                        return;
                    }
                    let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
                });
            }
        });
        (addr, hits, task)
    }

    #[tokio::test]
    async fn socks5h_proxy_routes_requests_and_enforces_auth() {
        let (target_addr, target_hits, target_task) = start_mock_http_target().await;
        let (proxy_addr, proxy_hits, proxy_task) =
            start_mock_socks5(Some(("mullvad".into(), "secret42".into()))).await;

        let proxy = ProxyConfig {
            url: format!("socks5h://127.0.0.1:{}", proxy_addr.port()),
            username: Some("mullvad".into()),
            password: Some(Secret::new("secret42")),
        };
        let client =
            guarded_client_with_proxy(NetPolicy::LOCAL_TESTING, "test/1", Some(&proxy)).unwrap();
        let body = client
            .get(format!("http://127.0.0.1:{}/ping", target_addr.port()))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert_eq!(body, "ok");
        assert_eq!(proxy_hits.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(target_hits.load(std::sync::atomic::Ordering::SeqCst), 1);

        // Wrong credentials must fail closed without reaching the target.
        let bad_proxy = ProxyConfig {
            url: format!("socks5h://127.0.0.1:{}", proxy_addr.port()),
            username: Some("mullvad".into()),
            password: Some(Secret::new("wrong")),
        };
        let bad_client =
            guarded_client_with_proxy(NetPolicy::LOCAL_TESTING, "test/1", Some(&bad_proxy))
                .unwrap();
        let err = bad_client
            .get(format!("http://127.0.0.1:{}/ping", target_addr.port()))
            .send()
            .await
            .unwrap_err();
        assert!(err.is_connect() || !err.to_string().is_empty());
        assert_eq!(target_hits.load(std::sync::atomic::Ordering::SeqCst), 1);

        proxy_task.abort();
        target_task.abort();
    }

    #[tokio::test]
    async fn dead_proxy_fails_closed_without_leaking_direct_traffic() {
        let (target_addr, target_hits, target_task) = start_mock_http_target().await;
        // Bind and immediately drop a listener to guarantee an unreachable port
        // (simulates a disconnected WireGuard/Mullvad tunnel).
        let dead_port = {
            let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            l.local_addr().unwrap().port()
        };
        let proxy = ProxyConfig {
            url: format!("socks5h://127.0.0.1:{dead_port}"),
            username: None,
            password: None,
        };
        let client =
            guarded_client_with_proxy(NetPolicy::LOCAL_TESTING, "test/1", Some(&proxy)).unwrap();
        let res = client
            .get(format!("http://127.0.0.1:{}/ping", target_addr.port()))
            .timeout(std::time::Duration::from_secs(3))
            .send()
            .await;
        assert!(res.is_err(), "request must fail when proxy is unreachable");
        assert_eq!(
            target_hits.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "target must never be contacted directly when proxy is down"
        );
        target_task.abort();
    }

    #[tokio::test]
    async fn http_proxy_routes_traffic_with_basic_auth() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_addr = listener.local_addr().unwrap();
        let seen_auth = Arc::new(std::sync::Mutex::new(String::new()));
        let seen_auth_c = Arc::clone(&seen_auth);
        let task = tokio::spawn(async move {
            if let Ok((mut s, _)) = listener.accept().await {
                let mut buf = [0u8; 4096];
                let n = s.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                *seen_auth_c.lock().unwrap() = req;
                let _ = s
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 7\r\nConnection: close\r\n\r\nproxied",
                    )
                    .await;
            }
        });

        let proxy = ProxyConfig {
            url: format!("http://localhost:{}", proxy_addr.port()),
            username: Some("bob".into()),
            password: Some(Secret::new("hunter2")),
        };
        let client =
            guarded_client_with_proxy(NetPolicy::LOCAL_TESTING, "test/1", Some(&proxy)).unwrap();
        let body = client
            .get("http://example.invalid/test")
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert_eq!(body, "proxied");
        let req = seen_auth.lock().unwrap().clone();
        assert!(
            req.to_ascii_lowercase()
                .contains("proxy-authorization: basic "),
            "expected Proxy-Authorization header in request: {req}"
        );
        task.abort();
    }
}
