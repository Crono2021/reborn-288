//! TLS suite fallback against the mock server.
//!
//! Lives in its own file (its own test binary and process) because it
//! switches the process-wide bulk TLS profile with
//! `reborn_core::tls::force_bulk_profile`: tests running in parallel in the
//! same process would get the restricted offer too.

use reborn_core::Secret;
use reborn_nntp::{Article, NntpConfig, NntpConnection, NntpError};
use reborn_testkit::nntp_server::{MockNntp, MockNntpConfig};

fn article(id: &str) -> Article {
    let data = b"hello world".repeat(100);
    let mut body = Vec::new();
    reborn_yenc::encode_part(
        &data,
        &reborn_yenc::PartHeader {
            name: "f.bin",
            part: 1,
            total: 1,
            file_size: data.len() as u64,
            offset: 0,
            file_crc32: None,
            line_len: 128,
        },
        &mut body,
    )
    .unwrap();
    Article::new(
        "poster <p@reborn.invalid>",
        &["alt.binaries.test".into()],
        "s yEnc (1/1)",
        id,
        body,
    )
    .unwrap()
}

#[tokio::test]
async fn tls_falls_back_to_aes_when_the_server_lacks_chacha20() {
    use reborn_core::tls;
    // CI hosts have hardware AES: force the restricted bulk offer. The
    // override is process-wide, which is why this test has its own file.
    tls::force_bulk_profile(Some(true));

    // A TLS 1.2 + 1.3 server without ChaCha20-Poly1305 rejects the first
    // offer; the connection must still come up, with the host remembered.
    let m = MockNntp::start(MockNntpConfig {
        tls: true,
        tls_without_chacha20: true,
        ..Default::default()
    })
    .await;
    let endpoint = format!("localhost:{}", m.addr.port());
    let mut c = NntpConfig::new("localhost", m.addr.port(), true)
        .with_credentials("user", Secret::new("pass"));
    c.ca_pem = m.ca_pem.clone();
    assert!(!tls::needs_aes(&endpoint));
    let mut conn = NntpConnection::connect(&c).await.unwrap();
    conn.post(&article("aes-fallback@reborn.invalid"))
        .await
        .unwrap();
    assert!(tls::needs_aes(&endpoint));
    // Later connections go straight to the compatible offer.
    NntpConnection::connect(&c).await.unwrap();

    // A server with ChaCha20-Poly1305 takes the restricted offer as is.
    let m2 = MockNntp::start(MockNntpConfig {
        tls: true,
        ..Default::default()
    })
    .await;
    let mut c2 = NntpConfig::new("localhost", m2.addr.port(), true)
        .with_credentials("user", Secret::new("pass"));
    c2.ca_pem = m2.ca_pem.clone();
    NntpConnection::connect(&c2).await.unwrap();
    assert!(!tls::needs_aes(&format!("localhost:{}", m2.addr.port())));

    // A failure that is not about suites keeps its original error and does
    // not mark the host.
    let untrusted = NntpConfig::new("localhost", m2.addr.port(), true)
        .with_credentials("user", Secret::new("pass"));
    assert!(matches!(
        NntpConnection::connect(&untrusted).await,
        Err(NntpError::Tls(_))
    ));
    assert!(!tls::needs_aes(&format!("localhost:{}", m2.addr.port())));

    tls::force_bulk_profile(None);
}
