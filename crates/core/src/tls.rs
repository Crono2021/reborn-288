//! TLS client configuration shared by NNTP and HTTP clients.
//!
//! * Crypto provider: `ring` (portable, no C toolchain requirements beyond cc).
//! * On CPUs without hardware AES (e.g. the Cortex-A72 of a Raspberry Pi 4)
//!   `ring` computes AES-GCM in software, so every config lists
//!   ChaCha20-Poly1305 first. Bulk-data configs ([`bulk_client_config`]: NNTP
//!   and download sources) additionally offer no TLS 1.3 AES-GCM suite there,
//!   because in TLS 1.3 many servers pick by their own preference. A TLS 1.3
//!   server without ChaCha20-Poly1305 fails such a handshake instead of
//!   falling back to TLS 1.2, so NNTP retries with the compatible list and
//!   remembers the host ([`needs_aes`]); `REBORN_TLS_KEEP_AES=1` turns the
//!   restriction off everywhere.
//! * Certificate validation is **always** on. Default trust is the operating
//!   system store (rustls-platform-verifier), so corporate/user-installed CAs
//!   work as users expect.
//! * For self-hosted servers with a private CA, an extra CA in PEM format can
//!   be supplied; certificates are then validated against that CA only.
//!   There is deliberately no "accept invalid certificates"
//!   option anywhere in the code base.

pub use rustls::ClientConfig;
use rustls::RootCertStore;
use rustls::pki_types::CertificateDer;
use rustls::pki_types::pem::PemObject;
use std::collections::HashSet;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

/// Set to `1` to keep offering AES-GCM in TLS 1.3 on CPUs without hardware
/// AES (see [`bulk_client_config`]).
pub const KEEP_AES_ENV: &str = "REBORN_TLS_KEEP_AES";

#[derive(Debug, thiserror::Error)]
pub enum TlsConfigError {
    #[error("invalid CA certificate PEM: {0}")]
    InvalidCa(String),
    #[error("TLS configuration error: {0}")]
    Rustls(#[from] rustls::Error),
}

fn has_hardware_aes() -> bool {
    #[cfg(target_arch = "aarch64")]
    {
        std::arch::is_aarch64_feature_detected!("aes")
    }
    #[cfg(target_arch = "x86_64")]
    {
        std::arch::is_x86_feature_detected!("aes")
    }
    #[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
    {
        false
    }
}

/// 0 = decide from the CPU and the environment, 1 = forced on, 2 = forced off.
static FORCE_BULK: AtomicU8 = AtomicU8::new(0);

/// Overrides [`bulk_profile_active`] (`None` restores the automatic choice).
/// For tests: hosts with hardware AES never restrict the suites otherwise.
/// The override is process-wide, so a test that uses it belongs in a test
/// binary of its own (one file under `tests/`).
#[doc(hidden)]
pub fn force_bulk_profile(force: Option<bool>) {
    let v = match force {
        None => 0,
        Some(true) => 1,
        Some(false) => 2,
    };
    FORCE_BULK.store(v, Ordering::Relaxed);
}

fn keep_aes_requested() -> bool {
    static KEEP: OnceLock<bool> = OnceLock::new();
    *KEEP.get_or_init(|| {
        std::env::var(KEEP_AES_ENV).is_ok_and(|v| !matches!(v.trim(), "" | "0" | "false" | "no"))
    })
}

/// `true` when [`bulk_client_config`] offers no TLS 1.3 AES-GCM suite: the
/// CPU has no hardware AES and `REBORN_TLS_KEEP_AES` is not set.
pub fn bulk_profile_active() -> bool {
    match FORCE_BULK.load(Ordering::Relaxed) {
        1 => true,
        2 => false,
        _ => !has_hardware_aes() && !keep_aes_requested(),
    }
}

fn build_crypto_provider(
    prefer_chacha20: bool,
    drop_tls13_aes_gcm: bool,
) -> rustls::crypto::CryptoProvider {
    let mut provider = rustls::crypto::ring::default_provider();
    if prefer_chacha20 {
        provider.cipher_suites.sort_by_key(|cs| {
            use rustls::CipherSuite::*;
            match cs.suite() {
                TLS13_CHACHA20_POLY1305_SHA256 => 0,
                TLS_ECDHE_ECDSA_WITH_CHACHA20_POLY1305_SHA256 => 1,
                TLS_ECDHE_RSA_WITH_CHACHA20_POLY1305_SHA256 => 2,
                _ => 3,
            }
        });
    }
    if drop_tls13_aes_gcm {
        // Reordering is not enough: in TLS 1.3 many servers pick by their own
        // preference (AES-GCM first), so software AES would still be used.
        // Offering no TLS 1.3 AES-GCM suite forces ChaCha20-Poly1305 there.
        provider.cipher_suites.retain(|cs| {
            !matches!(
                cs.suite(),
                rustls::CipherSuite::TLS13_AES_128_GCM_SHA256
                    | rustls::CipherSuite::TLS13_AES_256_GCM_SHA384
            )
        });
    }
    provider
}

/// The compatible provider: every `ring` suite, ChaCha20-Poly1305 first on
/// CPUs without hardware AES.
pub fn crypto_provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(build_crypto_provider(!has_hardware_aes(), false))
}

/// Installs `ring` as the process-wide default provider (idempotent). Needed
/// by libraries that build their own rustls config (e.g. reqwest).
pub fn install_default_provider() {
    let _ = build_crypto_provider(!has_hardware_aes(), false).install_default();
}

fn build_client_config(
    provider: Arc<rustls::crypto::CryptoProvider>,
    extra_ca_pem: Option<&[u8]>,
) -> Result<Arc<ClientConfig>, TlsConfigError> {
    let builder =
        ClientConfig::builder_with_provider(provider).with_safe_default_protocol_versions()?;
    let config = match extra_ca_pem {
        None => {
            use rustls_platform_verifier::BuilderVerifierExt;
            builder.with_platform_verifier()?.with_no_client_auth()
        }
        Some(pem) => {
            let mut roots = RootCertStore::empty();
            let mut added = 0;
            for cert in CertificateDer::pem_slice_iter(pem) {
                let cert = cert.map_err(|e| TlsConfigError::InvalidCa(e.to_string()))?;
                roots
                    .add(cert)
                    .map_err(|e| TlsConfigError::InvalidCa(e.to_string()))?;
                added += 1;
            }
            if added == 0 {
                return Err(TlsConfigError::InvalidCa("no certificates found".into()));
            }
            builder.with_root_certificates(roots).with_no_client_auth()
        }
    };
    Ok(Arc::new(config))
}

/// Builds a validating client config that offers every suite.
/// `extra_ca_pem`: optional private CA.
pub fn client_config(extra_ca_pem: Option<&[u8]>) -> Result<Arc<ClientConfig>, TlsConfigError> {
    build_client_config(crypto_provider(), extra_ca_pem)
}

/// Like [`client_config`], for connections that move bulk data. While
/// [`bulk_profile_active`] it offers no TLS 1.3 AES-GCM suite, so servers
/// negotiate ChaCha20-Poly1305 instead of software AES. A TLS 1.3 server
/// without ChaCha20-Poly1305 fails that handshake: callers that can should
/// retry with [`client_config`] and [`remember_needs_aes`].
pub fn bulk_client_config(
    extra_ca_pem: Option<&[u8]>,
) -> Result<Arc<ClientConfig>, TlsConfigError> {
    if bulk_profile_active() {
        build_client_config(Arc::new(build_crypto_provider(true, true)), extra_ca_pem)
    } else {
        client_config(extra_ca_pem)
    }
}

fn aes_endpoints() -> &'static Mutex<HashSet<String>> {
    static ENDPOINTS: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    ENDPOINTS.get_or_init(Mutex::default)
}

/// `true` when `endpoint` (`host:port`) rejected the restricted bulk offer
/// earlier in this process and must be given the compatible suite list.
pub fn needs_aes(endpoint: &str) -> bool {
    aes_endpoints()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .contains(endpoint)
}

/// Records that `endpoint` (`host:port`) needs the compatible suite list.
/// Returns `true` the first time.
pub fn remember_needs_aes(endpoint: &str) -> bool {
    aes_endpoints()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(endpoint.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn is_tls13_aes_gcm(cs: &rustls::SupportedCipherSuite) -> bool {
        matches!(
            cs.suite(),
            rustls::CipherSuite::TLS13_AES_128_GCM_SHA256
                | rustls::CipherSuite::TLS13_AES_256_GCM_SHA384
        )
    }

    #[test]
    fn chacha20_prioritized_without_hw_aes() {
        let stock = rustls::crypto::ring::default_provider().cipher_suites.len();

        // Compatible list without hardware AES: reordered, nothing removed.
        let p = build_crypto_provider(true, false);
        assert_eq!(
            p.cipher_suites[0].suite(),
            rustls::CipherSuite::TLS13_CHACHA20_POLY1305_SHA256
        );
        assert_eq!(p.cipher_suites.len(), stock);
        assert!(p.cipher_suites.iter().any(is_tls13_aes_gcm));

        // Bulk list: ChaCha20 first and no TLS 1.3 AES-GCM; the TLS 1.2 AES
        // suites stay.
        let p = build_crypto_provider(true, true);
        assert_eq!(
            p.cipher_suites[0].suite(),
            rustls::CipherSuite::TLS13_CHACHA20_POLY1305_SHA256
        );
        assert!(!p.cipher_suites.iter().any(is_tls13_aes_gcm));
        assert_eq!(p.cipher_suites.len(), stock - 2);

        // Hardware-AES hosts keep the stock suite list.
        assert_eq!(
            build_crypto_provider(false, false).cipher_suites.len(),
            stock
        );
    }

    #[test]
    fn endpoints_that_need_aes_are_remembered() {
        assert!(!needs_aes("news.example.invalid:563"));
        assert!(remember_needs_aes("news.example.invalid:563"));
        assert!(!remember_needs_aes("news.example.invalid:563"));
        assert!(needs_aes("news.example.invalid:563"));
        assert!(!needs_aes("news.example.invalid:443"));
    }
}
