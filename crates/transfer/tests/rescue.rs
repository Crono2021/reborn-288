//! End-to-end tests for surgical NZB segment rescue between two mock NNTP
//! servers (`source` → `target`).

use reborn_core::Secret;
use reborn_nntp::{Article, NntpConfig, NntpConnection, NntpError};
use reborn_nzb::{Nzb, NzbFile, Segment};
use reborn_testkit::nntp_server::{Fault, MockNntp, MockNntpConfig};
use reborn_transfer::rescue::{RescueConfig, RescueError, rescue_nzb};
use reborn_transfer::verify::download_file;
use reborn_yenc::{DEFAULT_LINE_LEN, PartHeader, encode_part};
use std::sync::atomic::Ordering;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

fn client_cfg(server: &MockNntp) -> NntpConfig {
    NntpConfig::new("127.0.0.1", server.addr.port(), false)
        .with_credentials("user", Secret::new("pass"))
}

fn fast_rescue_cfg() -> RescueConfig {
    RescueConfig {
        connections: 2,
        verify_retry_delay: Duration::ZERO,
        ..RescueConfig::default()
    }
}

/// Posts a multi-segment yEnc file to `server`, optionally skipping segments in
/// `skip_parts` (1-based) to simulate propagation losses, and returns `(Nzb, sha256)`.
async fn seed_file(
    server: &MockNntp,
    name: &str,
    parts: u32,
    part_size: usize,
    skip_parts: &[u32],
) -> (Nzb, String) {
    let total_bytes = parts as usize * part_size;
    let payload: Vec<u8> = (0..total_bytes)
        .map(|i| ((i.wrapping_mul(37).wrapping_add(13)) & 0xff) as u8)
        .collect();
    let mut sha = reborn_core::ResumableSha256::new();
    sha.update(&payload);
    let expected_sha = sha.finalize_hex();
    let file_crc = crc32fast::hash(&payload);

    let mut conn = NntpConnection::connect(&client_cfg(server)).await.unwrap();
    let groups = vec!["alt.binaries.test".to_string()];
    let poster = "tester <tester@mock.invalid>".to_string();
    let subject = format!("\"{name}\" yEnc (1/{parts})");
    let mut segments = Vec::with_capacity(parts as usize);

    for p in 1..=parts {
        let offset = (p - 1) as usize * part_size;
        let chunk = &payload[offset..offset + part_size];
        let mut body = Vec::new();
        encode_part(
            chunk,
            &PartHeader {
                name,
                part: p,
                total: parts,
                file_size: total_bytes as u64,
                offset: offset as u64,
                file_crc32: (p == parts).then_some(file_crc),
                line_len: DEFAULT_LINE_LEN,
            },
            &mut body,
        )
        .unwrap();
        let message_id = format!("rescue-{name}-{p}@mock.invalid");
        segments.push(Segment {
            number: p,
            bytes: body.len() as u64,
            message_id: message_id.clone(),
        });
        if !skip_parts.contains(&p) {
            let art = Article::new(&poster, &groups, &subject, &message_id, body).unwrap();
            conn.post(&art).await.unwrap();
        }
    }
    conn.quit().await;

    let nzb = Nzb {
        meta: vec![],
        files: vec![NzbFile {
            poster,
            date: 1_700_000_000,
            subject,
            groups,
            segments,
        }],
    };
    (nzb, expected_sha)
}

#[tokio::test]
async fn rescues_only_missing_segments_and_reconstructs_identical_file() {
    let source = MockNntp::start(MockNntpConfig::default()).await;
    let target = MockNntp::start(MockNntpConfig::default()).await;

    let (nzb, expected_sha) = seed_file(&source, "jaws.mkv", 10, 4096, &[]).await;
    let _ = seed_file(&target, "jaws.mkv", 10, 4096, &[2, 5, 9]).await;
    let posts_before = target.state.posts_accepted.load(Ordering::SeqCst);

    let outcome = rescue_nzb(
        &nzb,
        &client_cfg(&source),
        &client_cfg(&target),
        &fast_rescue_cfg(),
        CancellationToken::new(),
    )
    .await
    .unwrap();

    assert!(outcome.is_complete(), "{outcome:?}");
    assert_eq!(outcome.total_segments, 10);
    assert_eq!(outcome.already_present, 7);
    assert_eq!(outcome.missing_on_target, 3);
    assert_eq!(outcome.found_on_source, 3);
    assert_eq!(outcome.missing_on_source, 0);
    assert_eq!(outcome.posted, 3);
    assert_eq!(outcome.verified_on_target, 3);
    assert_eq!(outcome.message_id_not_preserved, 0);
    assert_eq!(outcome.failed, 0);
    assert_eq!(source.state.bodies_served.load(Ordering::SeqCst), 3);
    assert_eq!(
        target.state.posts_accepted.load(Ordering::SeqCst) - posts_before,
        3
    );

    // Downloading the whole file back from target now yields bit-exact SHA-256.
    let downloaded = download_file(&client_cfg(&target), &nzb.files[0], None)
        .await
        .unwrap();
    assert_eq!(downloaded.sha256, expected_sha);
}

#[tokio::test]
async fn dry_run_reports_counts_without_fetching_bodies_or_posting() {
    let source = MockNntp::start(MockNntpConfig::default()).await;
    let target = MockNntp::start(MockNntpConfig::default()).await;

    // Part 9 is missing on BOTH servers; parts 2 and 5 are missing only on target.
    let (nzb, _) = seed_file(&source, "dry.mkv", 10, 1024, &[9]).await;
    let _ = seed_file(&target, "dry.mkv", 10, 1024, &[2, 5, 9]).await;
    let posts_before = target.state.posts_received.load(Ordering::SeqCst);

    let mut cfg = fast_rescue_cfg();
    cfg.dry_run = true;
    cfg.max_segments = Some(1); // ignored during dry_run

    let outcome = rescue_nzb(
        &nzb,
        &client_cfg(&source),
        &client_cfg(&target),
        &cfg,
        CancellationToken::new(),
    )
    .await
    .unwrap();

    assert!(!outcome.is_complete());
    assert!(outcome.dry_run);
    assert_eq!(outcome.missing_on_target, 3);
    assert_eq!(outcome.found_on_source, 2);
    assert_eq!(outcome.missing_on_source, 1);
    assert_eq!(outcome.posted, 0);
    assert_eq!(source.state.bodies_served.load(Ordering::SeqCst), 0);
    assert_eq!(
        target.state.posts_received.load(Ordering::SeqCst),
        posts_before
    );
}

#[tokio::test]
async fn corrupt_yenc_body_on_source_is_rejected_and_not_posted() {
    let source = MockNntp::start(MockNntpConfig::default()).await;
    let target = MockNntp::start(MockNntpConfig::default()).await;

    let (nzb, _) = seed_file(&source, "bad.mkv", 6, 1024, &[]).await;
    let _ = seed_file(&target, "bad.mkv", 6, 1024, &[3, 4]).await;
    let posts_before = target.state.posts_received.load(Ordering::SeqCst);

    // Corrupt a payload byte inside segment 3 on source (breaks yEnc CRC32).
    {
        let mut map = source.state.articles.lock().unwrap();
        let art = map.get_mut(&nzb.files[0].segments[2].message_id).unwrap();
        let body = art.body.as_mut().unwrap();
        let mid = body.len() / 2;
        body[mid] = if body[mid] == b'A' { b'B' } else { b'A' };
    }

    let outcome = rescue_nzb(
        &nzb,
        &client_cfg(&source),
        &client_cfg(&target),
        &fast_rescue_cfg(),
        CancellationToken::new(),
    )
    .await
    .unwrap();

    assert!(!outcome.is_complete());
    assert_eq!(outcome.posted, 1);
    assert_eq!(outcome.verified_on_target, 1);
    assert_eq!(outcome.failed, 1);
    // Only the clean segment 4 was posted; corrupt segment 3 never reached target.
    assert_eq!(
        target.state.posts_received.load(Ordering::SeqCst) - posts_before,
        1
    );
    assert!(
        target
            .article(&nzb.files[0].segments[2].message_id)
            .is_none()
    );
    assert!(
        target
            .article(&nzb.files[0].segments[3].message_id)
            .is_some()
    );
}

#[tokio::test]
async fn max_segments_guard_refuses_oversized_rescue() {
    let source = MockNntp::start(MockNntpConfig::default()).await;
    let target = MockNntp::start(MockNntpConfig::default()).await;

    let (nzb, _) = seed_file(&source, "big.mkv", 8, 512, &[]).await;
    let _ = seed_file(&target, "big.mkv", 8, 512, &[1, 2, 3, 4, 5]).await;

    let mut cfg = fast_rescue_cfg();
    cfg.max_segments = Some(3);

    let err = rescue_nzb(
        &nzb,
        &client_cfg(&source),
        &client_cfg(&target),
        &cfg,
        CancellationToken::new(),
    )
    .await
    .unwrap_err();

    assert!(
        matches!(
            err,
            RescueError::TooManyMissing {
                missing: 5,
                limit: 3
            }
        ),
        "{err:?}"
    );
    assert_eq!(source.state.bodies_served.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn detects_target_that_accepts_post_without_preserving_message_id() {
    let source = MockNntp::start(MockNntpConfig::default()).await;
    let target = MockNntp::start(MockNntpConfig::default()).await;

    let (nzb, _) = seed_file(&source, "rewrite.mkv", 4, 512, &[]).await;
    let _ = seed_file(&target, "rewrite.mkv", 4, 512, &[2]).await;
    // Simulate a server that replies 240 without storing under the original ID.
    target.push_faults([Some(Fault::AcceptButLose)]);

    let outcome = rescue_nzb(
        &nzb,
        &client_cfg(&source),
        &client_cfg(&target),
        &fast_rescue_cfg(),
        CancellationToken::new(),
    )
    .await
    .unwrap();

    assert!(!outcome.is_complete());
    assert_eq!(outcome.posted, 1);
    assert_eq!(outcome.verified_on_target, 0);
    assert_eq!(outcome.message_id_not_preserved, 1);
}

#[tokio::test]
async fn reconciles_ambiguous_post_via_stat() {
    let source = MockNntp::start(MockNntpConfig::default()).await;
    let target = MockNntp::start(MockNntpConfig::default()).await;

    let (nzb, _) = seed_file(&source, "ambig.mkv", 4, 512, &[]).await;
    let _ = seed_file(&target, "ambig.mkv", 4, 512, &[3]).await;
    // Target stores the article and drops the socket before replying 240.
    target.push_faults([Some(Fault::AcceptThenDrop)]);

    let outcome = rescue_nzb(
        &nzb,
        &client_cfg(&source),
        &client_cfg(&target),
        &fast_rescue_cfg(),
        CancellationToken::new(),
    )
    .await
    .unwrap();

    assert!(outcome.is_complete(), "{outcome:?}");
    assert_eq!(outcome.posted, 1);
    assert_eq!(outcome.verified_on_target, 1);
}

#[tokio::test]
async fn posting_not_permitted_aborts_immediately() {
    let source = MockNntp::start(MockNntpConfig::default()).await;
    let target = MockNntp::start(MockNntpConfig {
        posting_allowed: false,
        ..MockNntpConfig::default()
    })
    .await;

    let (nzb, _) = seed_file(&source, "ro.mkv", 5, 512, &[]).await;

    let mut cfg = fast_rescue_cfg();
    cfg.connections = 1;
    let err = rescue_nzb(
        &nzb,
        &client_cfg(&source),
        &client_cfg(&target),
        &cfg,
        CancellationToken::new(),
    )
    .await
    .unwrap_err();

    assert!(
        matches!(err, RescueError::TargetNntp(NntpError::PostingNotPermitted)),
        "{err:?}"
    );
    // Stopped on the first segment instead of downloading all 5.
    assert_eq!(source.state.bodies_served.load(Ordering::SeqCst), 1);
}
