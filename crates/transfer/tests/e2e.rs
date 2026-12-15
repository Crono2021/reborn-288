//! End-to-end tests of the transfer engine against local mocks:
//! synthetic HTTP origin → engine → mock NNTP → NZB → download back → SHA-256.

use reborn_core::{ByteRate, Secret};
use reborn_nntp::NntpConfig;
use reborn_nzb::Nzb;
use reborn_providers::net_guard::NetPolicy;
use reborn_providers::{HttpByteSource, HttpClientOptions};
use reborn_testkit::http_origin::{FileSpec, HttpOrigin};
use reborn_testkit::nntp_server::{Fault, MockNntp, MockNntpConfig};
use reborn_testkit::synthetic;
use reborn_transfer::engine::FileInput;
use reborn_transfer::verify::download_file;
use reborn_transfer::*;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tokio::sync::Semaphore;

const SEG: u64 = 100_000;

fn nntp_cfg(m: &MockNntp) -> NntpConfig {
    NntpConfig::new("127.0.0.1", m.addr.port(), false).with_credentials("user", Secret::new("pass"))
}

fn engine_cfg() -> EngineConfig {
    EngineConfig {
        segment_size: SEG,
        buffer_budget: 8 * 1024 * 1024,
        nntp_connections: 4,
        newsgroups: vec!["alt.binaries.test".into()],
        backoff_base: Duration::from_millis(10),
        backoff_max: Duration::from_millis(100),
        par2: Par2Config::disabled(),
        ..Default::default()
    }
}

fn engine(m: &MockNntp, store: CheckpointStore) -> Engine {
    Engine::new(
        engine_cfg(),
        nntp_cfg(m),
        store,
        Arc::new(Limits::unlimited()),
    )
    .unwrap()
}

fn engine_standard(m: &MockNntp, store: CheckpointStore) -> Engine {
    let mut cfg = engine_cfg();
    cfg.obfuscation = ObfuscationConfig::standard();
    Engine::new(cfg, nntp_cfg(m), store, Arc::new(Limits::unlimited())).unwrap()
}

fn input(origin: &HttpOrigin, name: &str, size: u64, file_id: &str) -> FileInput {
    let src = HttpByteSource::new(
        Secret::new(origin.url(name)),
        HttpClientOptions {
            policy: NetPolicy::LOCAL_TESTING,
        },
    )
    .unwrap();
    FileInput {
        file_id: file_id.into(),
        job_id: "job-1".into(),
        file_index: 0,
        file_count: 1,
        original_name: name.into(),
        path: vec![],
        size,
        source: Arc::new(src),
    }
}

/// Value of header `name` (e.g. `"From"`) in a stored article.
fn header(m: &MockNntp, message_id: &str, name: &str) -> String {
    let a = m.article(message_id).expect("article stored");
    let prefix = format!("{name}: ");
    a.headers
        .lines()
        .find_map(|l| l.strip_prefix(prefix.as_str()))
        .unwrap_or_else(|| panic!("no {name} header"))
        .to_string()
}

/// The single `From:` used by every article of `nzb` (panics if mixed),
/// checked against the NZB `poster` and the Message-ID domains.
fn job_poster(m: &MockNntp, nzb: &reborn_nzb::Nzb) -> (String, String) {
    let poster = nzb.files[0].poster.clone();
    let domain = poster
        .rsplit_once('@')
        .unwrap()
        .1
        .trim_end_matches('>')
        .to_string();
    for f in &nzb.files {
        assert_eq!(f.poster, poster, "one poster per job");
        for s in &f.segments {
            assert_eq!(header(m, &s.message_id, "From"), poster);
            assert_eq!(
                s.message_id.rsplit_once('@').unwrap().1,
                domain,
                "Message-ID domain is the job's"
            );
        }
    }
    (poster, domain)
}

async fn roundtrip_sha(m: &MockNntp, nzb_xml: &str) -> Vec<String> {
    let nzb = Nzb::parse(nzb_xml.as_bytes()).expect("valid NZB");
    let mut out = vec![];
    for f in &nzb.files {
        out.push(download_file(&nntp_cfg(m), f, None).await.unwrap().sha256);
    }
    out
}

#[tokio::test]
async fn transfers_and_reconstructs_identical_bytes() {
    let origin = HttpOrigin::start().await;
    let m = MockNntp::start(MockNntpConfig::default()).await;
    let size = 2_345_678; // not a multiple of the segment size
    origin.add("movie.mkv", FileSpec::new(size, 42));
    let e = engine(&m, CheckpointStore::open_in_memory().unwrap());
    let p = Arc::new(Progress::default());
    let out = transfer_job(
        &e,
        "job-1",
        vec![input(&origin, "movie.mkv", size, "f1")],
        &TransferControl::new(),
        std::slice::from_ref(&p),
    )
    .await
    .unwrap();
    let expected = synthetic::sha256_hex(42, size);
    assert_eq!(
        out.files[0].record.sha256.as_deref(),
        Some(expected.as_str()),
        "engine SHA-256"
    );
    let xml = out.nzb.to_xml().unwrap();
    assert_eq!(
        roundtrip_sha(&m, &xml).await,
        vec![expected],
        "reconstructed SHA-256"
    );
    let total = size.div_ceil(SEG);
    assert_eq!(m.article_count() as u64, total);
    assert_eq!(out.files[0].posted, total);
    let snap = p.snapshot();
    assert_eq!(snap.bytes_confirmed, size);
    assert_eq!(snap.segments_confirmed, total);
    // The default engine never publishes the original name (D29) and in strong
    // mode (D36) randomizes per-article NNTP headers so even `publish_name`
    // only appears in the private NZB, not in NNTP article headers.
    let first = &out.nzb.files[0].segments[0].message_id;
    let headers = &m.article(first).unwrap().headers;
    assert!(!headers.contains("movie"), "headers leak the original name");
    assert!(
        !headers.contains(&out.files[0].record.publish_name),
        "strong mode hides publish_name from NNTP article headers"
    );
    assert!(xml.contains(&out.files[0].record.publish_name));
    assert!(out.files[0].record.publish_name.ends_with(".mkv"));
    assert!(!xml.contains("movie"), "NZB leaks the original name");
    assert!(m.state.max_concurrent_connections.load(Ordering::SeqCst) <= 4);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn connection_gate_caps_concurrent_connections_across_overlapping_jobs() {
    let origin = HttpOrigin::start().await;
    let m = MockNntp::start(MockNntpConfig::default()).await;
    let size = 9 * SEG + 17;
    origin.add("a.bin", FileSpec::new(size, 14));
    origin.add("b.bin", FileSpec::new(size, 28));
    let pool = Arc::new(NntpPool::new());
    let gate = Arc::new(Semaphore::new(4));
    let scenario = |name, job_id: &'static str| {
        let mut f = input(&origin, name, size, job_id);
        f.job_id = job_id.into();
        let mut cfg = engine_cfg();
        // Three buffered segments per reader exercise posters waiting for
        // permits while other posters are waiting on an empty queue.
        cfg.buffer_budget = 680 * 1024;
        let e = Engine::new(
            cfg,
            nntp_cfg(&m),
            CheckpointStore::open_in_memory().unwrap(),
            Arc::new(Limits::new(ByteRate::UNLIMITED, ByteRate(3_000_000))),
        )
        .unwrap()
        .with_pool(Arc::clone(&pool))
        .with_connection_gate(Arc::clone(&gate));
        async move {
            transfer_job(
                &e,
                job_id,
                vec![f],
                &TransferControl::new(),
                &[Arc::new(Progress::default())],
            )
            .await
            .unwrap()
        }
    };
    let (a, b) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(scenario("a.bin", "job-a"), scenario("b.bin", "job-b"))
    })
    .await
    .expect("overlap must drain without starving either job");
    assert_eq!(gate.available_permits(), 4);
    pool.close_all().await;
    assert!(m.state.max_concurrent_connections.load(Ordering::SeqCst) <= 4);
    for (out, seed) in [(a, 14), (b, 28)] {
        assert_eq!(
            roundtrip_sha(&m, &out.nzb.to_xml().unwrap()).await,
            vec![synthetic::sha256_hex(seed, size)]
        );
    }
}

#[tokio::test]
async fn on_tail_fires_before_par2_finishes() {
    let origin = HttpOrigin::start().await;
    let m = MockNntp::start(MockNntpConfig::default()).await;
    let size = 3 * SEG + 23;
    origin.add("file.bin", FileSpec::new(size, 33));
    let store = CheckpointStore::open_in_memory().unwrap();
    let cfg = EngineConfig {
        par2: Par2Config {
            redundancy_percent: 50,
            ..Par2Config::default()
        },
        ..engine_cfg()
    };
    let e = Engine::new(
        cfg,
        nntp_cfg(&m),
        store.clone(),
        Arc::new(Limits::unlimited()),
    )
    .unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    for expected in [1, 2] {
        let p = Arc::new(Progress::default());
        let store = store.clone();
        let progress = Arc::clone(&p);
        let count = Arc::clone(&calls);
        let out = transfer_job_with_hooks(
            &e,
            "job-1",
            vec![input(&origin, "file.bin", size, "tail-file")],
            &TransferControl::new(),
            &[p],
            JobHooks {
                on_tail: Some(Arc::new(move || {
                    if expected == 1 {
                        assert_eq!(progress.bytes_downloaded.load(Ordering::Relaxed), size);
                        assert!(store.par2_set("tail-file", 0).unwrap().is_none());
                    }
                    count.fetch_add(1, Ordering::SeqCst);
                })),
                ..JobHooks::default()
            },
        )
        .await
        .unwrap();
        assert!(!out.par2_files.is_empty());
        assert_eq!(calls.load(Ordering::SeqCst), expected);
    }
}

#[tokio::test]
async fn random_names_hide_original_and_manifest_restores() {
    let origin = HttpOrigin::start().await;
    let m = MockNntp::start(MockNntpConfig::default()).await;
    origin.add("Private Name.iso", FileSpec::new(300_000, 7));
    let e = engine(&m, CheckpointStore::open_in_memory().unwrap());
    let out = transfer_job(
        &e,
        "job-1",
        vec![input(&origin, "Private Name.iso", 300_000, "f1")],
        &TransferControl::new(),
        &[Arc::new(Progress::default())],
    )
    .await
    .unwrap();
    let xml = out.nzb.to_xml().unwrap();
    assert!(
        !xml.contains("Private"),
        "NZB must not contain the original name"
    );
    for s in &out.nzb.files[0].segments {
        let a = m.article(&s.message_id).unwrap();
        assert!(!a.headers.contains("Private"));
        assert!(!String::from_utf8_lossy(a.body.as_ref().unwrap()).contains("Private"));
    }
    let mf = &out.manifest.files[0];
    assert_eq!(mf.original_name, "Private Name.iso");
    assert_eq!(mf.publish_name.len(), 26 + ".iso".len());
    assert!(
        mf.publish_name.ends_with(".iso"),
        "extension kept for client compatibility"
    );
    let nzb = Nzb::parse(xml.as_bytes()).unwrap();
    let d = download_file(&nntp_cfg(&m), &nzb.files[0], None)
        .await
        .unwrap();
    assert_eq!(
        d.name, mf.publish_name,
        "standard clients see the random name"
    );
    assert_eq!(
        d.sha256, mf.sha256,
        "manifest hash lets the user verify and rename"
    );
}

#[tokio::test]
async fn each_job_posts_under_its_own_random_identity() {
    let origin = HttpOrigin::start().await;
    let m = MockNntp::start(MockNntpConfig::default()).await;
    origin.add("a.part1.rar", FileSpec::new(250_000, 1));
    origin.add("a.part2.rar", FileSpec::new(150_000, 2));
    origin.add("b.mkv", FileSpec::new(120_000, 3));
    let e = engine_standard(&m, CheckpointStore::open_in_memory().unwrap());
    let ctl = TransferControl::new();
    let mut files = vec![
        input(&origin, "a.part1.rar", 250_000, "a1"),
        input(&origin, "a.part2.rar", 150_000, "a2"),
    ];
    files[1].file_index = 1;
    for f in &mut files {
        f.job_id = "job-a".into();
        f.file_count = 2;
    }
    let a = transfer_job(
        &e,
        "job-a",
        files,
        &ctl,
        &[Arc::new(Progress::default()), Arc::new(Progress::default())],
    )
    .await
    .unwrap();
    let mut b_in = input(&origin, "b.mkv", 120_000, "b1");
    b_in.job_id = "job-b".into();
    let b = transfer_job(
        &e,
        "job-b",
        vec![b_in],
        &ctl,
        &[Arc::new(Progress::default())],
    )
    .await
    .unwrap();

    let (pa, da) = job_poster(&m, &a.nzb);
    let (pb, db) = job_poster(&m, &b.nzb);
    assert_ne!(pa, pb, "different jobs, different From");
    assert_ne!(da, db, "different jobs, different Message-ID domain");
    for p in [&pa, &pb] {
        assert!(!p.contains("reborn"), "no fixed, shared marker: {p}");
        assert!(!p.contains(".invalid"), "{p}");
    }
    assert_eq!(
        roundtrip_sha(&m, &b.nzb.to_xml().unwrap()).await,
        vec![synthetic::sha256_hex(3, 120_000)]
    );
}

#[tokio::test]
async fn ambiguous_posts_are_reconciled_without_duplicates() {
    let origin = HttpOrigin::start().await;
    let m = MockNntp::start(MockNntpConfig::default()).await;
    let size = 1_000_000;
    origin.add("a.bin", FileSpec::new(size, 9));
    m.push_faults([
        None,
        Some(Fault::AcceptThenDrop),
        Some(Fault::DropBeforeStore),
        Some(Fault::Reject(400, "server busy".into())),
        None,
        Some(Fault::AcceptThenDrop),
    ]);
    let e = engine(&m, CheckpointStore::open_in_memory().unwrap());
    let out = transfer_job(
        &e,
        "j",
        vec![input(&origin, "a.bin", size, "f1")],
        &TransferControl::new(),
        &[Arc::new(Progress::default())],
    )
    .await
    .unwrap();
    let total = size.div_ceil(SEG);
    assert_eq!(
        m.article_count() as u64,
        total,
        "exactly one article per segment"
    );
    assert_eq!(m.state.posts_accepted.load(Ordering::SeqCst), total);
    let xml = out.nzb.to_xml().unwrap();
    assert_eq!(
        roundtrip_sha(&m, &xml).await,
        vec![synthetic::sha256_hex(9, size)]
    );
}

async fn resume_case(range_support: bool) {
    let origin = HttpOrigin::start().await;
    let m = MockNntp::start(MockNntpConfig::default()).await;
    let size = 3_000_000;
    let mut spec = FileSpec::new(size, 11);
    spec.range_support = range_support;
    spec.throttle_bps = 3_000_000; // ~1 s for the whole file
    origin.add("r.bin", spec);
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("cp.db");

    // First run: cancel part-way ("app closed").
    {
        let e = engine(&m, CheckpointStore::open(&db).unwrap());
        let ctl = TransferControl::new();
        let p = Arc::new(Progress::default());
        let c2 = ctl.clone();
        let p2 = Arc::clone(&p);
        tokio::spawn(async move {
            while p2.segments_confirmed.load(Ordering::Relaxed) < 8 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            c2.cancel();
        });
        let r = transfer_job(
            &e,
            "j",
            vec![input(&origin, "r.bin", size, "f1")],
            &ctl,
            &[p],
        )
        .await;
        assert!(matches!(r, Err(TransferError::Cancelled)), "{r:?}");
    }
    let posted_first = m.state.posts_accepted.load(Ordering::SeqCst);
    assert!(
        posted_first >= 8 && posted_first < size.div_ceil(SEG),
        "partial: {posted_first}"
    );
    let publish_name_first = CheckpointStore::open(&db)
        .unwrap()
        .file("f1")
        .unwrap()
        .unwrap()
        .publish_name;

    // Second run from the checkpoint (fresh process state, same DB).
    origin.update("r.bin", |s| s.throttle_bps = 0);
    let served_before = origin.state.bytes_served.load(Ordering::Relaxed);
    let e = engine(&m, CheckpointStore::open(&db).unwrap());
    let out = transfer_job(
        &e,
        "j",
        vec![input(&origin, "r.bin", size, "f1")],
        &TransferControl::new(),
        &[Arc::new(Progress::default())],
    )
    .await
    .unwrap();
    let total = size.div_ceil(SEG);
    assert_eq!(
        m.state.posts_accepted.load(Ordering::SeqCst),
        total,
        "nothing re-posted"
    );
    assert_eq!(m.state.duplicates_rejected.load(Ordering::SeqCst), 0);
    assert_eq!(
        out.files[0].record.publish_name, publish_name_first,
        "random name persists across resume"
    );
    // In strong mode (default), every article has its own random From/Subject,
    // while the NZB keeps one random poster per job.
    assert!(!out.nzb.files[0].poster.contains("reborn"));
    assert_eq!(out.files[0].posted + out.files[0].skipped, total);
    assert!(
        out.files[0].skipped >= 8,
        "confirmed segments are not re-posted"
    );
    let served_second = origin.state.bytes_served.load(Ordering::Relaxed) - served_before;
    if range_support {
        assert!(
            served_second < size,
            "with Range only the remainder is downloaded ({served_second})"
        );
    } else {
        assert_eq!(
            served_second, size,
            "without Range the file is re-read from the start"
        );
    }
    let expected = synthetic::sha256_hex(11, size);
    assert_eq!(
        out.files[0].record.sha256.as_deref(),
        Some(expected.as_str())
    );
    assert_eq!(
        roundtrip_sha(&m, &out.nzb.to_xml().unwrap()).await,
        vec![expected]
    );
    if range_support {
        assert!(origin.state.range_requests.load(Ordering::Relaxed) >= 1);
    }
}

#[tokio::test]
async fn resumes_after_interruption_with_range() {
    resume_case(true).await;
}

#[tokio::test]
async fn resumes_after_interruption_without_range() {
    resume_case(false).await;
}

#[tokio::test]
async fn completed_file_is_idempotent() {
    let origin = HttpOrigin::start().await;
    let m = MockNntp::start(MockNntpConfig::default()).await;
    origin.add("x.bin", FileSpec::new(250_000, 3));
    let store = CheckpointStore::open_in_memory().unwrap();
    let e = engine(&m, store.clone());
    let ctl = TransferControl::new();
    let progress = [Arc::new(Progress::default())];
    let a = transfer_job(
        &e,
        "j",
        vec![input(&origin, "x.bin", 250_000, "f1")],
        &ctl,
        &progress,
    )
    .await
    .unwrap();
    let requests = origin.state.requests.load(Ordering::Relaxed);
    let b = transfer_job(
        &e,
        "j",
        vec![input(&origin, "x.bin", 250_000, "f1")],
        &ctl,
        &progress,
    )
    .await
    .unwrap();
    assert_eq!(a.nzb.files[0].segments, b.nzb.files[0].segments);
    assert_eq!(
        origin.state.requests.load(Ordering::Relaxed),
        requests,
        "no download for completed file"
    );
    assert_eq!(m.state.posts_received.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn detects_changed_source_on_resume() {
    let origin = HttpOrigin::start().await;
    let m = MockNntp::start(MockNntpConfig::default()).await;
    let size = 2_000_000;
    let mut spec = FileSpec::new(size, 5);
    spec.throttle_bps = 2_000_000;
    spec.etag = None; // weak origin: only CRC comparison can detect the change
    origin.add("c.bin", spec);
    let store = CheckpointStore::open_in_memory().unwrap();
    let e = engine(&m, store.clone());
    let ctl = TransferControl::new();
    let p = Arc::new(Progress::default());
    let (c2, p2) = (ctl.clone(), Arc::clone(&p));
    tokio::spawn(async move {
        while p2.segments_confirmed.load(Ordering::Relaxed) < 5 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        c2.cancel();
    });
    let _ = transfer_job(
        &e,
        "j",
        vec![input(&origin, "c.bin", size, "f1")],
        &ctl,
        &[p],
    )
    .await;
    origin.update("c.bin", |s| {
        s.seed = 6; // same size, different content
        s.throttle_bps = 0;
    });
    let r = transfer_job(
        &e,
        "j",
        vec![input(&origin, "c.bin", size, "f1")],
        &TransferControl::new(),
        &[Arc::new(Progress::default())],
    )
    .await;
    assert!(matches!(r, Err(TransferError::SourceChanged(_))), "{r:?}");
    // Controlled recovery: reset (old IDs kept as orphans) and start over.
    let orphans = store.reset_file("f1", "source changed").unwrap();
    assert!(orphans >= 5);
    let out = transfer_job(
        &e,
        "j",
        vec![input(&origin, "c.bin", size, "f1")],
        &TransferControl::new(),
        &[Arc::new(Progress::default())],
    )
    .await
    .unwrap();
    assert_eq!(
        out.files[0].record.sha256.as_deref(),
        Some(synthetic::sha256_hex(6, size).as_str())
    );
}

#[tokio::test]
async fn pause_stops_progress_and_resume_continues() {
    let origin = HttpOrigin::start().await;
    let m = MockNntp::start(MockNntpConfig::default()).await;
    let size = 2_000_000;
    let mut spec = FileSpec::new(size, 1);
    spec.throttle_bps = 4_000_000;
    origin.add("p.bin", spec);
    let e = engine(&m, CheckpointStore::open_in_memory().unwrap());
    let ctl = TransferControl::new();
    let p = Arc::new(Progress::default());
    let (c2, p2) = (ctl.clone(), Arc::clone(&p));
    let checker = tokio::spawn(async move {
        while p2.segments_confirmed.load(Ordering::Relaxed) < 3 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        c2.pause();
        tokio::time::sleep(Duration::from_millis(300)).await; // let in-flight drain
        let a = p2.bytes_downloaded.load(Ordering::Relaxed);
        tokio::time::sleep(Duration::from_millis(400)).await;
        let b = p2.bytes_downloaded.load(Ordering::Relaxed);
        c2.resume();
        (a, b)
    });
    let out = transfer_job(
        &e,
        "j",
        vec![input(&origin, "p.bin", size, "f1")],
        &ctl,
        &[p],
    )
    .await
    .unwrap();
    let (a, b) = checker.await.unwrap();
    // While paused the reader stops; TCP buffers may still deliver a little.
    assert!(b - a < 300_000, "downloaded {} bytes while paused", b - a);
    assert_eq!(
        out.files[0].record.sha256.as_deref(),
        Some(synthetic::sha256_hex(1, size).as_str())
    );
}

/// Stopping a throttled upload: posters leave on cancel while the segment
/// queue is full, so the reader must not wait on it forever.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancel_with_throttled_upload_returns() {
    let origin = HttpOrigin::start().await;
    let m = MockNntp::start(MockNntpConfig::default()).await;
    let size = 8_000_000;
    origin.add("t.bin", FileSpec::new(size, 4));
    let limits = Arc::new(Limits::new(ByteRate::UNLIMITED, ByteRate(400_000)));
    let e = Engine::new(
        engine_cfg(),
        nntp_cfg(&m),
        CheckpointStore::open_in_memory().unwrap(),
        limits,
    )
    .unwrap();
    let ctl = TransferControl::new();
    let p = Arc::new(Progress::default());
    let (c2, p2) = (ctl.clone(), Arc::clone(&p));
    tokio::spawn(async move {
        while p2.segments_confirmed.load(Ordering::Relaxed) < 2 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        c2.cancel();
    });
    let r = tokio::time::timeout(
        Duration::from_secs(10),
        transfer_job(
            &e,
            "j",
            vec![input(&origin, "t.bin", size, "f1")],
            &ctl,
            &[p],
        ),
    )
    .await
    .expect("a cancelled transfer must return even with a full queue");
    assert!(matches!(r, Err(TransferError::Cancelled)), "{r:?}");
}

#[tokio::test]
async fn bad_usenet_credentials_stop_with_account_error() {
    let origin = HttpOrigin::start().await;
    let m = MockNntp::start(MockNntpConfig::default()).await;
    origin.add("a.bin", FileSpec::new(200_000, 1));
    let mut nntp = nntp_cfg(&m);
    nntp.password = Some(Secret::new("wrong"));
    let e = Engine::new(
        engine_cfg(),
        nntp,
        CheckpointStore::open_in_memory().unwrap(),
        Arc::new(Limits::unlimited()),
    )
    .unwrap();
    let r = transfer_job(
        &e,
        "j",
        vec![input(&origin, "a.bin", 200_000, "f1")],
        &TransferControl::new(),
        &[Arc::new(Progress::default())],
    )
    .await;
    let err = r.unwrap_err();
    assert!(err.is_account_problem(), "{err:?}");
    assert_eq!(m.article_count(), 0);
}

#[tokio::test]
async fn upload_rate_limit_is_respected_and_adjustable() {
    let origin = HttpOrigin::start().await;
    let m = MockNntp::start(MockNntpConfig::default()).await;
    let size = 1_500_000;
    origin.add("l.bin", FileSpec::new(size, 2));
    let limits = Arc::new(Limits::new(ByteRate::UNLIMITED, ByteRate(1_000_000)));
    let e = Engine::new(
        engine_cfg(),
        nntp_cfg(&m),
        CheckpointStore::open_in_memory().unwrap(),
        Arc::clone(&limits),
    )
    .unwrap();
    let start = std::time::Instant::now();
    transfer_job(
        &e,
        "j",
        vec![input(&origin, "l.bin", size, "f1")],
        &TransferControl::new(),
        &[Arc::new(Progress::default())],
    )
    .await
    .unwrap();
    let t = start.elapsed().as_secs_f64();
    // ~1.53 MB of articles at 1 MB/s minus the 0.25 s burst
    assert!(t > 1.0, "too fast for the limit: {t}s");

    // raising the limit at runtime speeds up a running transfer
    origin.add("l2.bin", FileSpec::new(size, 3));
    limits.upload.set_rate(ByteRate(200_000));
    let l2 = Arc::clone(&limits);
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(300)).await;
        l2.upload.set_rate(ByteRate::UNLIMITED);
    });
    let start = std::time::Instant::now();
    transfer_job(
        &e,
        "j2",
        vec![input(&origin, "l2.bin", size, "f2")],
        &TransferControl::new(),
        &[Arc::new(Progress::default())],
    )
    .await
    .unwrap();
    assert!(
        start.elapsed().as_secs_f64() < 3.0,
        "limit change was not applied live"
    );
}

#[tokio::test]
async fn multi_file_job_and_mid_stream_disconnect() {
    let origin = HttpOrigin::start().await;
    let m = MockNntp::start(MockNntpConfig::default()).await;
    let mut a = FileSpec::new(700_000, 21);
    a.fail_after_bytes = Some(250_000);
    a.failures_remaining = 2; // two broken downloads, reconnects via Range
    origin.add("part1.rar", a);
    origin.add("part2.rar", FileSpec::new(123_457, 22));
    let e = engine(&m, CheckpointStore::open_in_memory().unwrap());
    let mut f1 = input(&origin, "part1.rar", 700_000, "f1");
    let mut f2 = input(&origin, "part2.rar", 123_457, "f2");
    f1.file_count = 2;
    f2.file_count = 2;
    f2.file_index = 1;
    let out = transfer_job(
        &e,
        "j",
        vec![f1, f2],
        &TransferControl::new(),
        &[Arc::new(Progress::default()), Arc::new(Progress::default())],
    )
    .await
    .unwrap();
    assert_eq!(out.nzb.files.len(), 2);
    // subject carries the file counter and the random name, not the original
    let publish = &out.files[0].record.publish_name;
    assert_ne!(publish, "part1.rar");
    assert!(
        out.nzb.files[0]
            .subject
            .starts_with(&format!("[1/2] - \"{publish}\""))
    );
    let shas = roundtrip_sha(&m, &out.nzb.to_xml().unwrap()).await;
    assert_eq!(
        shas,
        vec![
            synthetic::sha256_hex(21, 700_000),
            synthetic::sha256_hex(22, 123_457)
        ]
    );
}

#[tokio::test]
async fn empty_file() {
    let origin = HttpOrigin::start().await;
    let m = MockNntp::start(MockNntpConfig::default()).await;
    origin.add("empty.txt", FileSpec::new(0, 1));
    let e = engine(&m, CheckpointStore::open_in_memory().unwrap());
    let out = transfer_job(
        &e,
        "j",
        vec![input(&origin, "empty.txt", 0, "f1")],
        &TransferControl::new(),
        &[Arc::new(Progress::default())],
    )
    .await
    .unwrap();
    assert_eq!(out.nzb.files[0].segments.len(), 1);
    assert_eq!(
        roundtrip_sha(&m, &out.nzb.to_xml().unwrap()).await,
        vec![synthetic::sha256_hex(1, 0)]
    );
}

#[tokio::test]
async fn duplicate_looking_rejections_are_verified_with_stat() {
    let origin = HttpOrigin::start().await;
    let m = MockNntp::start(MockNntpConfig::default()).await;
    let size = 450_000;
    origin.add("d.bin", FileSpec::new(size, 77));
    // The server says "duplicate" but did NOT store the article.
    m.push_faults([Some(Fault::Reject(441, "435 duplicate article".into()))]);
    let e = engine(&m, CheckpointStore::open_in_memory().unwrap());
    let out = transfer_job(
        &e,
        "j",
        vec![input(&origin, "d.bin", size, "f1")],
        &TransferControl::new(),
        &[Arc::new(Progress::default())],
    )
    .await
    .unwrap();
    assert_eq!(
        m.article_count() as u64,
        size.div_ceil(SEG),
        "every segment really exists on the server"
    );
    assert_eq!(
        roundtrip_sha(&m, &out.nzb.to_xml().unwrap()).await,
        vec![synthetic::sha256_hex(77, size)]
    );
}

/// An account that is already partly busy (or a server still counting old
/// sessions) answers "502 too many connections". Before, that was taken as
/// bad credentials and stopped the worker; now the posters that do get in
/// carry on and the rest wait for room.
#[tokio::test]
async fn too_many_connections_does_not_stop_the_transfer() {
    let origin = HttpOrigin::start().await;
    let m = MockNntp::start(MockNntpConfig {
        max_connections: 2,
        ..MockNntpConfig::default()
    })
    .await;
    let size = 1_234_567;
    origin.add("busy.mkv", FileSpec::new(size, 9));
    let e = engine(&m, CheckpointStore::open_in_memory().unwrap()); // 4 posters
    let out = transfer_job(
        &e,
        "busy",
        vec![input(&origin, "busy.mkv", size, "f1")],
        &TransferControl::new(),
        &[Arc::new(Progress::default())],
    )
    .await
    .unwrap();
    let expected = synthetic::sha256_hex(9, size);
    let xml = out.nzb.to_xml().unwrap();
    assert_eq!(roundtrip_sha(&m, &xml).await, vec![expected]);
    assert_eq!(m.article_count() as u64, size.div_ceil(SEG));
}

#[test]
fn articles_carry_a_date_header() {
    let a = reborn_nntp::Article::new(
        "a@b.example",
        &["alt.binaries.test".to_string()],
        "s",
        "id@b.example",
        b"x\r\n".to_vec(),
    )
    .unwrap();
    let mut out = Vec::new();
    futures::executor::block_on(a.write_dot_stuffed(&mut out)).unwrap();
    let text = String::from_utf8(out).unwrap();
    let date = text
        .lines()
        .find_map(|l| l.strip_prefix("Date: "))
        .expect("Date header");
    assert!(date.ends_with(" GMT"), "{date}");
}

#[tokio::test]
async fn strong_obfuscation_randomizes_every_article_while_keeping_nzb_streamable() {
    use std::collections::HashSet;

    let origin = HttpOrigin::start().await;
    let m = MockNntp::start(MockNntpConfig::default()).await;
    let size = 450_000;
    origin.add("Pelicula.Secreta.2026.mkv", FileSpec::new(size, 42));

    let e = engine(&m, CheckpointStore::open_in_memory().unwrap());
    let out = transfer_job(
        &e,
        "job-strong",
        vec![input(&origin, "Pelicula.Secreta.2026.mkv", size, "f1")],
        &TransferControl::new(),
        &[Arc::new(Progress::default())],
    )
    .await
    .unwrap();

    let nzb_file = &out.nzb.files[0];
    assert!(nzb_file.segments.len() >= 5);
    // The NZB keeps the random name + .mkv extension so Stremio/Nuvio/NZBDav
    // can stream directly.
    assert!(nzb_file.subject.contains(".mkv"));
    assert!(!nzb_file.subject.contains("Pelicula"));

    // On Usenet, every segment must have its own unlinkable From, Subject,
    // Message-ID domain and yEnc name (without extension or yEnc markers).
    let mut froms = HashSet::new();
    let mut subjects = HashSet::new();
    let mut domains = HashSet::new();
    let mut yenc_names = HashSet::new();
    for seg in &nzb_file.segments {
        let from = header(&m, &seg.message_id, "From");
        let subj = header(&m, &seg.message_id, "Subject");
        let domain = seg.message_id.rsplit_once('@').unwrap().1.to_string();
        assert!(!subj.contains(".mkv"), "article subject leaked ext: {subj}");
        assert!(
            !subj.contains("yEnc"),
            "article subject leaked yEnc: {subj}"
        );
        assert!(
            !subj.contains(&out.files[0].record.publish_name),
            "article subject leaked publish_name: {subj}"
        );
        let art = m.article(&seg.message_id).unwrap();
        let part = reborn_yenc::decode_part(art.body.as_deref().unwrap()).unwrap();
        assert!(
            !part.name.contains(".mkv"),
            "yEnc name leaked ext: {}",
            part.name
        );
        assert!(froms.insert(from));
        assert!(subjects.insert(subj));
        assert!(domains.insert(domain));
        assert!(yenc_names.insert(part.name));
    }

    // Rebuilding from the NZB yields exact original bytes and SHA-256.
    let d = download_file(&nntp_cfg(&m), nzb_file, None).await.unwrap();
    assert_eq!(d.name, out.files[0].record.publish_name);
    assert_eq!(d.sha256, synthetic::sha256_hex(42, size));
    assert_eq!(d.sha256, out.manifest.files[0].sha256);
}

#[tokio::test]
async fn strong_obfuscation_sanitizes_mkv_headers_preserving_tracks_and_clusters() {
    use reborn_providers::{ByteSource, OpenedStream, SourceError, Validators};

    fn enc_id(id: u32) -> Vec<u8> {
        let b = id.to_be_bytes();
        let i = b.iter().position(|&x| x != 0).unwrap_or(3);
        b[i..].to_vec()
    }
    fn enc_sz(len: usize) -> Vec<u8> {
        for w in 1usize..=8 {
            if (len as u64) <= (1u64 << (7 * w)) - 2 {
                let v = (1u64 << (7 * w)) | (len as u64);
                return (0..w)
                    .map(|i| ((v >> (8 * (w - 1 - i))) & 0xFF) as u8)
                    .collect();
            }
        }
        unreachable!()
    }
    fn elem(id: u32, payload: &[u8]) -> Vec<u8> {
        [enc_id(id), enc_sz(payload.len()), payload.to_vec()].concat()
    }

    struct MemSource(Vec<u8>);
    #[async_trait::async_trait]
    impl ByteSource for MemSource {
        async fn open(&self, offset: u64) -> Result<OpenedStream, SourceError> {
            let start = (offset as usize).min(self.0.len());
            let chunks: Vec<Result<bytes::Bytes, SourceError>> = self.0[start..]
                .chunks(16_384)
                .map(|c| Ok(bytes::Bytes::copy_from_slice(c)))
                .collect();
            Ok(OpenedStream {
                start_offset: start as u64,
                range_supported: true,
                validators: Validators {
                    size: Some(self.0.len() as u64),
                    ..Default::default()
                },
                name_hints: Default::default(),
                stream: Box::pin(futures::stream::iter(chunks)),
            })
        }
    }

    let ebml = elem(0x1A45_DFA3, &elem(0x4282, b"matroska"));
    let info_body = [
        elem(0x7BA9, b"Mi.Pelicula.Privada.2026.2160p-GROUP"),
        elem(0x4D80, b"libebml v1.4.5"),
        elem(0x5741, b"mkvmerge v86.0"),
        elem(0x73A4, &[0xCC; 16]),
    ]
    .concat();
    let crc = crc32fast::hash(&info_body);
    let info = elem(
        0x1549_A966,
        &[elem(0xBF, &crc.to_le_bytes()), info_body].concat(),
    );
    let tracks = elem(0x1654_AE6B, b"VIDEO_HEVC_AUDIO_CASTELLANO_SUBS_FORZADOS");
    let attachments = elem(0x1941_A469, b"SUBTITLE_FONT_TTF");
    let cluster = elem(0x1F43_B675, &vec![0x7Au8; 250_000]);
    let seg_body = [info, tracks.clone(), attachments.clone(), cluster.clone()].concat();
    let mkv = [ebml, elem(0x1853_8067, &seg_body)].concat();

    let m = MockNntp::start(MockNntpConfig::default()).await;
    let e = engine(&m, CheckpointStore::open_in_memory().unwrap());
    let out = transfer_job(
        &e,
        "job-mkv",
        vec![FileInput {
            file_id: "mkv-1".into(),
            job_id: "job-mkv".into(),
            file_index: 0,
            file_count: 1,
            original_name: "Mi.Pelicula.Privada.2026.mkv".into(),
            path: vec![],
            size: mkv.len() as u64,
            source: Arc::new(MemSource(mkv.clone())),
        }],
        &TransferControl::new(),
        &[Arc::new(Progress::default())],
    )
    .await
    .unwrap();

    let mut rebuilt = Vec::new();
    let d = download_file(&nntp_cfg(&m), &out.nzb.files[0], Some(&mut rebuilt))
        .await
        .unwrap();
    assert_eq!(
        rebuilt.len(),
        mkv.len(),
        "exact same byte length for seeking"
    );
    assert_eq!(d.sha256, out.manifest.files[0].sha256);

    let text = String::from_utf8_lossy(&rebuilt);
    assert!(!text.contains("Mi.Pelicula.Privada"));
    assert!(!text.contains("mkvmerge"));
    assert!(!text.contains("libebml"));
    // Streaming probe ran BEFORE MkvSanitizer wiped Segment/Info/Title, so
    // the coordinator receives the original container title while Usenet never sees it.
    let probed = out.files[0]
        .media_info
        .as_ref()
        .expect("streaming media_info captured");
    assert_eq!(
        probed.container_title,
        "Mi.Pelicula.Privada.2026.2160p-GROUP"
    );
    // Tracks, attachments and cluster must be untouched bit-for-bit.
    assert!(
        rebuilt
            .windows(tracks.len())
            .any(|w| w == tracks.as_slice())
    );
    assert!(
        rebuilt
            .windows(attachments.len())
            .any(|w| w == attachments.as_slice())
    );
    assert!(
        rebuilt
            .windows(cluster.len())
            .any(|w| w == cluster.as_slice())
    );
}

#[tokio::test]
async fn strong_obfuscation_sanitizes_mp4_in_place_and_keeps_tracks() {
    use reborn_providers::{ByteSource, OpenedStream, SourceError, Validators};

    struct MemSource(Vec<u8>);
    #[async_trait::async_trait]
    impl ByteSource for MemSource {
        async fn open(&self, offset: u64) -> Result<OpenedStream, SourceError> {
            let start = (offset as usize).min(self.0.len());
            let chunks: Vec<Result<bytes::Bytes, SourceError>> = self.0[start..]
                .chunks(16_384)
                .map(|c| Ok(bytes::Bytes::copy_from_slice(c)))
                .collect();
            Ok(OpenedStream {
                start_offset: start as u64,
                range_supported: true,
                validators: Validators {
                    size: Some(self.0.len() as u64),
                    ..Default::default()
                },
                name_hints: Default::default(),
                stream: Box::pin(futures::stream::iter(chunks)),
            })
        }
    }

    fn mp4_box(typ: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(8 + payload.len());
        out.extend_from_slice(&((8 + payload.len()) as u32).to_be_bytes());
        out.extend_from_slice(typ);
        out.extend_from_slice(payload);
        out
    }
    fn itunes_tag(atom: &[u8; 4], text: &str) -> Vec<u8> {
        let mut data = vec![0, 0, 0, 1, 0, 0, 0, 0];
        data.extend_from_slice(text.as_bytes());
        mp4_box(atom, &mp4_box(b"data", &data))
    }

    let ftyp = mp4_box(b"ftyp", b"isom\0\0\x02\0isomiso2mp41");
    let mut mvhd_body = vec![0u8; 100];
    mvhd_body[12..16].copy_from_slice(&1000u32.to_be_bytes());
    mvhd_body[16..20].copy_from_slice(&7_200_000u32.to_be_bytes());
    let mvhd = mp4_box(b"mvhd", &mvhd_body);

    let ilst = mp4_box(
        b"ilst",
        &[
            itunes_tag(b"\xA9nam", "Mi.Pelicula.MP4.2026.2160p-GROUP"),
            itunes_tag(b"\xA9too", "Lavf61.7.100"),
        ]
        .concat(),
    );
    let meta = mp4_box(b"meta", &[vec![0u8; 4], ilst].concat());
    let chpl = mp4_box(b"chpl", b"\x01\x00\x00\x00\x00\x00\x00\x00\x01Intro");
    let udta = mp4_box(b"udta", &[meta, chpl.clone()].concat());

    let mdia = mp4_box(b"mdia", b"VIDEO_HEVC_STSD_STCO_OFFSET_TABLE_UNMODIFIED");
    let trak = mp4_box(b"trak", &mdia);
    let moov = mp4_box(b"moov", &[mvhd, udta, trak].concat());
    let mdat = mp4_box(b"mdat", &vec![0x5Du8; 250_000]);
    let mp4 = [ftyp, moov, mdat.clone()].concat();

    let m = MockNntp::start(MockNntpConfig::default()).await;
    let e = engine(&m, CheckpointStore::open_in_memory().unwrap());
    let out = transfer_job(
        &e,
        "job-mp4",
        vec![FileInput {
            file_id: "mp4-1".into(),
            job_id: "job-mp4".into(),
            file_index: 0,
            file_count: 1,
            original_name: "Mi.Pelicula.MP4.2026.mp4".into(),
            path: vec![],
            size: mp4.len() as u64,
            source: Arc::new(MemSource(mp4.clone())),
        }],
        &TransferControl::new(),
        &[Arc::new(Progress::default())],
    )
    .await
    .unwrap();

    let mut rebuilt = Vec::new();
    let d = download_file(&nntp_cfg(&m), &out.nzb.files[0], Some(&mut rebuilt))
        .await
        .unwrap();
    assert_eq!(
        rebuilt.len(),
        mp4.len(),
        "exact same byte length for stco/co64 seeking"
    );
    assert_eq!(d.sha256, out.manifest.files[0].sha256);

    let text = String::from_utf8_lossy(&rebuilt);
    assert!(!text.contains("Mi.Pelicula.MP4"));
    assert!(!text.contains("Lavf61"));

    // Streaming probe ran BEFORE MediaSanitizer wiped moov/udta/meta, so
    // the coordinator receives the original container title while Usenet never sees it.
    let probed = out.files[0]
        .media_info
        .as_ref()
        .expect("streaming media_info captured");
    assert_eq!(probed.container_title, "Mi.Pelicula.MP4.2026.2160p-GROUP");
    assert_eq!(probed.container_ext, "mp4");

    // Chapters, track mdia/sample tables and mdat payload must be untouched bit-for-bit.
    assert!(rebuilt.windows(chpl.len()).any(|w| w == chpl.as_slice()));
    assert!(rebuilt.windows(mdia.len()).any(|w| w == mdia.as_slice()));
    assert!(rebuilt.windows(mdat.len()).any(|w| w == mdat.as_slice()));
}

#[tokio::test]
async fn default_par2_posts_obfuscated_recovery_volumes_and_repairs_damage() {
    let origin = HttpOrigin::start().await;
    let m = MockNntp::start(MockNntpConfig::default()).await;
    let size = 2_345_678;
    origin.add("Pelicula.4K.2026.mkv", FileSpec::new(size, 99));

    // EngineConfig::default() has PAR2 enabled by default (5% redundancy,
    // machine-sized auto max RAM: 128 MiB..1 GiB) and strong per-article
    // obfuscation enabled.
    let cfg = EngineConfig {
        segment_size: SEG,
        buffer_budget: 8 * 1024 * 1024,
        nntp_connections: 4,
        newsgroups: vec!["alt.binaries.test".into()],
        backoff_base: Duration::from_millis(10),
        backoff_max: Duration::from_millis(100),
        ..Default::default()
    };
    assert!(cfg.par2.is_enabled());
    assert_eq!(cfg.par2.redundancy_percent, 5);
    assert!(cfg.par2.effective_max_ram_bytes() >= 128 * 1024 * 1024);

    let e = Engine::new(
        cfg,
        nntp_cfg(&m),
        CheckpointStore::open_in_memory().unwrap(),
        Arc::new(Limits::unlimited()),
    )
    .unwrap();
    let out = transfer_job(
        &e,
        "job-par2",
        vec![input(&origin, "Pelicula.4K.2026.mkv", size, "f1")],
        &TransferControl::new(),
        &[Arc::new(Progress::default())],
    )
    .await
    .unwrap();

    // Manifest lists only the original data file; NZB includes data + PAR2 volumes.
    assert_eq!(out.manifest.files.len(), 1);
    assert!(out.par2_files.len() >= 2, "index + >=1 recovery volume");
    assert_eq!(out.nzb.files.len(), 1 + out.par2_files.len());

    // Every PAR2 article posted to Usenet must also have obfuscated headers.
    for pf in &out.par2_files {
        assert!(pf.subject.contains(".par2"));
        for seg in &pf.segments {
            let subj = header(&m, &seg.message_id, "Subject");
            assert!(!subj.contains(".par2"), "PAR2 article leaked ext: {subj}");
            assert!(!subj.contains("yEnc"), "PAR2 article leaked yEnc: {subj}");
        }
    }

    // Download every file from the NZB (data + PAR2 volumes) to a temp dir.
    let dir = tempfile::tempdir().unwrap();
    let mut data_path = None;
    let mut index_path = None;
    for f in &out.nzb.files {
        let mut bytes = Vec::new();
        let d = download_file(&nntp_cfg(&m), f, Some(&mut bytes))
            .await
            .unwrap();
        let path = dir.path().join(&d.name);
        std::fs::write(&path, &bytes).unwrap();
        if d.name.ends_with(".mkv") {
            assert_eq!(d.sha256, synthetic::sha256_hex(99, size));
            data_path = Some(path);
        } else if d.name.ends_with(".par2") && !d.name.contains(".vol") {
            index_path = Some(path);
        }
    }
    let data_path = data_path.expect("downloaded mkv");
    let index_path = index_path.expect("downloaded par2 index");

    // If real par2cmdline is installed, corrupt a full 100 KB Usenet segment
    // and assert par2 repair restores the exact original bytes!
    if std::process::Command::new("par2")
        .arg("-V")
        .output()
        .is_ok()
    {
        let original = std::fs::read(&data_path).unwrap();
        let mut damaged = original.clone();
        damaged[SEG as usize..2 * SEG as usize].fill(0x00);
        std::fs::write(&data_path, &damaged).unwrap();

        let repair = std::process::Command::new("par2")
            .arg("repair")
            .arg("-q")
            .arg(&index_path)
            .output()
            .unwrap();
        assert!(
            repair.status.success(),
            "par2 repair failed: {}",
            String::from_utf8_lossy(&repair.stderr)
        );
        assert_eq!(std::fs::read(&data_path).unwrap(), original);
    }
}

#[tokio::test]
async fn par2_rebuilds_on_multi_file_retry_skips_par2_inputs_and_accounts_traffic() {
    let origin = HttpOrigin::start().await;
    let m = MockNntp::start(MockNntpConfig::default()).await;
    let size1 = 1_500_000;
    let size_existing_par2 = 250_000;
    let size2 = 1_500_000;
    origin.add("ep1.mkv", FileSpec::new(size1, 11));
    origin.add("existing.par2", FileSpec::new(size_existing_par2, 12));
    // ep2.mkv is missing on run 1 so the job fails after ep1.mkv + its PAR2
    // + existing.par2 have already completed.

    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("cp.db");
    let cfg = EngineConfig {
        segment_size: SEG,
        buffer_budget: 8 * 1024 * 1024,
        nntp_connections: 4,
        newsgroups: vec!["alt.binaries.test".into()],
        backoff_base: Duration::from_millis(5),
        backoff_max: Duration::from_millis(20),
        max_source_reopens: 0,
        ..Default::default()
    };

    let make_inputs = || {
        let mut f1 = input(&origin, "ep1.mkv", size1, "f1");
        let mut f2 = input(&origin, "existing.par2", size_existing_par2, "f2");
        let mut f3 = input(&origin, "ep2.mkv", size2, "f3");
        f1.job_id = "multi-par2".into();
        f2.job_id = "multi-par2".into();
        f3.job_id = "multi-par2".into();
        f1.file_count = 3;
        f2.file_count = 3;
        f3.file_count = 3;
        f2.file_index = 1;
        f3.file_index = 2;
        vec![f1, f2, f3]
    };

    // Run 1: fails on ep2.mkv, after ep1.mkv + PAR2 + existing.par2 completed.
    let e1 = Engine::new(
        cfg.clone(),
        nntp_cfg(&m),
        CheckpointStore::open(&db).unwrap(),
        Arc::new(Limits::unlimited()),
    )
    .unwrap();
    let p1 = vec![
        Arc::new(Progress::default()),
        Arc::new(Progress::default()),
        Arc::new(Progress::default()),
    ];
    assert!(
        transfer_job(
            &e1,
            "multi-par2",
            make_inputs(),
            &TransferControl::new(),
            &p1
        )
        .await
        .is_err()
    );
    // Download bytes for ep1.mkv must NOT include its in-memory PAR2 volumes,
    // while upload bytes MUST include both ep1.mkv and its PAR2 volumes!
    let snap1 = p1[0].snapshot();
    assert_eq!(snap1.bytes_downloaded, size1);
    assert!(
        snap1.bytes_uploaded > size1 + SEG,
        "upload accounting must include PAR2 volumes ({})",
        snap1.bytes_uploaded
    );

    // Run 2: make ep2.mkv available and retry from checkpoint.
    origin.add("ep2.mkv", FileSpec::new(size2, 13));
    let e2 = Engine::new(
        cfg,
        nntp_cfg(&m),
        CheckpointStore::open(&db).unwrap(),
        Arc::new(Limits::unlimited()),
    )
    .unwrap();
    let p2 = vec![
        Arc::new(Progress::default()),
        Arc::new(Progress::default()),
        Arc::new(Progress::default()),
    ];
    let out = transfer_job(
        &e2,
        "multi-par2",
        make_inputs(),
        &TransferControl::new(),
        &p2,
    )
    .await
    .unwrap();

    // ep1.mkv's PAR2 set was rebuilt from SQLite, ep2.mkv got its PAR2 set,
    // and existing.par2 did NOT get a nested `.par2.par2` set!
    assert_eq!(out.manifest.files.len(), 3);
    assert!(out.par2_files.len() >= 4, "PAR2 sets for both ep1 and ep2");
    assert_eq!(out.nzb.files.len(), 3 + out.par2_files.len());
    for pf in &out.par2_files {
        assert!(
            !pf.subject.contains(".par2.par2") && !pf.subject.contains(".par2.vol"),
            "must not generate PAR2 of an existing .par2 input: {}",
            pf.subject
        );
    }
    let total_nzb_segs: usize = out.nzb.files.iter().map(|f| f.segments.len()).sum();
    assert_eq!(
        m.article_count(),
        total_nzb_segs,
        "no duplicate or orphaned articles across multi-file retry"
    );

    // Verify reset_file also orphans PAR2 volume segments cleanly.
    let store = CheckpointStore::open(&db).unwrap();
    let orphaned = store.reset_file("f1", "source changed").unwrap();
    assert!(
        orphaned > size1.div_ceil(SEG),
        "reset_file must orphan both parent and PAR2 segments ({orphaned})"
    );
    assert!(store.par2_set("f1", 0).unwrap().is_none());
}

#[tokio::test]
async fn par2_interrupted_during_volume_upload_and_before_commit_recovers_cleanly() {
    use reborn_transfer::Par2Config;
    use reborn_transfer::checkpoint::{Par2SetRecord, Par2SetState};

    let origin = HttpOrigin::start().await;
    let m = MockNntp::start(MockNntpConfig::default()).await;
    const SEG: u64 = 65_536;
    let size = 6 * SEG + 777; // 7 data segments
    origin.add("movie.mkv", FileSpec::new(size, 42));

    // Allow the 7 data segments + 1 PAR2 index segment to succeed, then fail
    // the first recovery volume POST.
    let mut faults: Vec<Option<Fault>> = vec![None; 8];
    faults.push(Some(Fault::DropBeforeStore));
    m.push_faults(faults);

    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("cp.db");
    let cfg = EngineConfig {
        segment_size: SEG,
        buffer_budget: 8 * 1024 * 1024,
        nntp_connections: 1,
        newsgroups: vec!["alt.binaries.test".into()],
        max_post_attempts: 1,
        backoff_base: Duration::from_millis(5),
        backoff_max: Duration::from_millis(20),
        par2: Par2Config {
            redundancy_percent: 10,
            max_ram_bytes: Some(16 * 1024 * 1024),
        },
        ..Default::default()
    };

    let make_input = || {
        let mut f = input(&origin, "movie.mkv", size, "f-int");
        f.job_id = "job-int".into();
        f
    };

    // Attempt 1: data file + index `.par2` complete; recovery volume fails.
    let e1 = Engine::new(
        cfg.clone(),
        nntp_cfg(&m),
        CheckpointStore::open(&db).unwrap(),
        Arc::new(Limits::unlimited()),
    )
    .unwrap();
    assert!(
        transfer_job(
            &e1,
            "job-int",
            vec![make_input()],
            &TransferControl::new(),
            &[Arc::new(Progress::default())],
        )
        .await
        .is_err()
    );
    let store_mid = CheckpointStore::open(&db).unwrap();
    let set_mid = store_mid.par2_set("f-int", 0).unwrap().expect("plan saved");
    assert_eq!(set_mid.state, Par2SetState::InProgress);
    assert!(set_mid.volume_file_ids.len() >= 2);
    // Index volume already completed before failure.
    assert_eq!(
        store_mid
            .file(&set_mid.volume_file_ids[0])
            .unwrap()
            .unwrap()
            .status,
        reborn_transfer::checkpoint::FileStatus::Complete
    );

    // Attempt 2: recovers the interrupted PAR2 set deterministically, skipping
    // the completed parent + index volume and finishing the recovery volume.
    let e2 = Engine::new(
        cfg.clone(),
        nntp_cfg(&m),
        CheckpointStore::open(&db).unwrap(),
        Arc::new(Limits::unlimited()),
    )
    .unwrap();
    let out2 = transfer_job(
        &e2,
        "job-int",
        vec![make_input()],
        &TransferControl::new(),
        &[Arc::new(Progress::default())],
    )
    .await
    .unwrap();
    assert_eq!(out2.par2_files.len(), set_mid.volume_file_ids.len());
    assert_eq!(out2.nzb.files.len(), 1 + out2.par2_files.len());
    assert!(out2.warnings.is_empty());
    let expected_articles: usize = out2.nzb.files.iter().map(|f| f.segments.len()).sum();
    assert_eq!(
        m.article_count(),
        expected_articles,
        "no duplicate articles after interrupted PAR2 retry"
    );

    // Boundary 2: simulate a crash after every volume completed but before
    // `complete_par2_set` committed. Retry must finalize and rebuild with 0
    // new network articles and 0 source reads.
    let store_b2 = CheckpointStore::open(&db).unwrap();
    store_b2
        .record_par2_set(
            "f-int",
            0,
            &Par2SetRecord {
                volume_file_ids: set_mid.volume_file_ids.clone(),
                state: Par2SetState::InProgress,
                capped: false,
                redundancy_percent: 10,
                max_ram_bytes: 16 * 1024 * 1024,
            },
        )
        .unwrap();
    let e3 = Engine::new(
        cfg,
        nntp_cfg(&m),
        CheckpointStore::open(&db).unwrap(),
        Arc::new(Limits::unlimited()),
    )
    .unwrap();
    let out3 = transfer_job(
        &e3,
        "job-int",
        vec![make_input()],
        &TransferControl::new(),
        &[Arc::new(Progress::default())],
    )
    .await
    .unwrap();
    assert_eq!(out3.par2_files.len(), set_mid.volume_file_ids.len());
    assert_eq!(m.article_count(), expected_articles);
    assert_eq!(
        CheckpointStore::open(&db)
            .unwrap()
            .par2_set("f-int", 0)
            .unwrap()
            .unwrap()
            .state,
        Par2SetState::Complete
    );
}

#[tokio::test]
async fn persistent_pool_reuses_connections_across_par2_and_jobs() {
    let origin = HttpOrigin::start().await;
    let m = MockNntp::start(MockNntpConfig {
        max_connections: 6,
        ..Default::default()
    })
    .await;
    let size = SEG * 20;
    origin.add("ep1.mkv", FileSpec::new(size, 11));
    origin.add("ep2.mkv", FileSpec::new(size, 22));

    let pool = Arc::new(NntpPool::new());
    let cfg = EngineConfig {
        segment_size: SEG,
        nntp_connections: 6,
        newsgroups: vec!["alt.binaries.test".into()],
        par2: Par2Config {
            redundancy_percent: 10,
            max_ram_bytes: Some(16 * 1024 * 1024),
        },
        ..Default::default()
    };

    let make_engine = || {
        Engine::new(
            cfg.clone(),
            nntp_cfg(&m),
            CheckpointStore::open_in_memory().unwrap(),
            Arc::new(Limits::unlimited()),
        )
        .unwrap()
        .with_pool(Arc::clone(&pool))
    };

    let e1 = make_engine();
    let out1 = transfer_job(
        &e1,
        "job-pool-1",
        vec![input(&origin, "ep1.mkv", size, "f-pool-1")],
        &TransferControl::new(),
        &[Arc::new(Progress::default())],
    )
    .await
    .unwrap();
    assert!(!out1.par2_files.is_empty());
    assert!(pool.idle_count(&nntp_cfg(&m)) > 0);

    let e2 = make_engine();
    let out2 = transfer_job(
        &e2,
        "job-pool-2",
        vec![input(&origin, "ep2.mkv", size, "f-pool-2")],
        &TransferControl::new(),
        &[Arc::new(Progress::default())],
    )
    .await
    .unwrap();
    assert!(!out2.par2_files.is_empty());

    // Across 2 jobs × (1 main file + multiple PAR2 volumes), the server must
    // never have seen more than 6 total connections opened or active at once.
    let total_opened = m.state.connections_total.load(Ordering::SeqCst);
    let max_concurrent = m.state.max_concurrent_connections.load(Ordering::SeqCst);
    assert!(
        total_opened <= 6,
        "expected <= 6 total connections across 2 jobs + PAR2, got {total_opened}"
    );
    assert!(
        max_concurrent <= 6,
        "expected <= 6 concurrent connections, got {max_concurrent}"
    );

    pool.close_all().await;
    assert_eq!(pool.idle_count(&nntp_cfg(&m)), 0);
}

#[test]
fn recommended_buffer_budget_scales_with_connections() {
    let low = EngineConfig {
        nntp_connections: 8,
        ..Default::default()
    };
    assert!(low.recommended_buffer_budget() <= reborn_transfer::engine::DEFAULT_BUFFER_BUDGET);

    let high = EngineConfig {
        nntp_connections: 40,
        ..Default::default()
    };
    assert!(high.recommended_buffer_budget() > reborn_transfer::engine::DEFAULT_BUFFER_BUDGET);
}

#[tokio::test]
async fn stale_pooled_connection_recovers_without_account_error() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;

    // Minimal server: connection #1 authenticates cleanly, then simulates an
    // idle session expiry (`480`) on the very first `POST`. Connection #2
    // accepts `POST` normally.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let conn_num = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let conn_num_srv = Arc::clone(&conn_num);
    let srv = tokio::spawn(async move {
        loop {
            let Ok((sock, _)) = listener.accept().await else {
                break;
            };
            let n = conn_num_srv.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(async move {
                let mut reader = BufReader::new(sock);
                let _ = reader.get_mut().write_all(b"200 ready\r\n").await;
                let mut line = Vec::new();
                loop {
                    line.clear();
                    if reader.read_until(b'\n', &mut line).await.unwrap_or(0) == 0 {
                        break;
                    }
                    let cmd = String::from_utf8_lossy(&line).trim().to_ascii_uppercase();
                    if cmd.starts_with("AUTHINFO USER") {
                        let _ = reader.get_mut().write_all(b"381 pass\r\n").await;
                    } else if cmd.starts_with("AUTHINFO PASS") {
                        let _ = reader.get_mut().write_all(b"281 ok\r\n").await;
                    } else if cmd == "CAPABILITIES" {
                        let _ = reader
                            .get_mut()
                            .write_all(b"101 caps\r\nPOST\r\n.\r\n")
                            .await;
                    } else if cmd == "POST" {
                        if n == 0 {
                            // Stale idle session returning 480 before 340.
                            let _ = reader
                                .get_mut()
                                .write_all(b"480 session timed out\r\n")
                                .await;
                            break;
                        }
                        let _ = reader.get_mut().write_all(b"340 send\r\n").await;
                        loop {
                            line.clear();
                            if reader.read_until(b'\n', &mut line).await.unwrap_or(0) == 0 {
                                return;
                            }
                            if line == b".\r\n" {
                                break;
                            }
                        }
                        let _ = reader.get_mut().write_all(b"240 ok\r\n").await;
                        line.clear();
                    } else if cmd == "QUIT" {
                        let _ = reader.get_mut().write_all(b"205 bye\r\n").await;
                        break;
                    }
                }
            });
        }
    });

    let cfg_nntp =
        NntpConfig::new("127.0.0.1", addr.port(), false).with_credentials("u", Secret::new("p"));
    let pool = Arc::new(NntpPool::new());
    // Seed the pool with connection #1 (which will return 480 on first POST).
    let stale = reborn_nntp::NntpConnection::connect(&cfg_nntp)
        .await
        .unwrap();
    pool.put(&cfg_nntp, stale, 1).await;

    let origin = HttpOrigin::start().await;
    let size = SEG * 2;
    origin.add("tiny.bin", FileSpec::new(size, 99));
    let e = Engine::new(
        EngineConfig {
            segment_size: SEG,
            nntp_connections: 1,
            newsgroups: vec!["alt.binaries.test".into()],
            par2: Par2Config::disabled(),
            ..Default::default()
        },
        cfg_nntp,
        CheckpointStore::open_in_memory().unwrap(),
        Arc::new(Limits::unlimited()),
    )
    .unwrap()
    .with_pool(Arc::clone(&pool));

    let p = Arc::new(Progress::default());
    let out = transfer_job(
        &e,
        "job-stale",
        vec![input(&origin, "tiny.bin", size, "f-stale")],
        &TransferControl::new(),
        std::slice::from_ref(&p),
    )
    .await
    .unwrap();
    assert_eq!(out.files[0].posted, 2);
    assert_eq!(p.snapshot().post_retries, 0);
    assert_eq!(conn_num.load(Ordering::SeqCst), 2);
    pool.close_all().await;
    srv.abort();
}

#[tokio::test]
async fn poster_after_stale_socket_reuses_pool_on_connection_limit() {
    use std::sync::atomic::AtomicUsize;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;
    use tokio::sync::Notify;

    // Mock server with strict 1-slot cap once the stale socket fails:
    // - Conn #1 (healthy): serves POST normally; returned to pool when done.
    // - Conn #2 (stale): returns 480 on first POST (forces `retried_stale = true`).
    // - Conn #3+ while Conn #1 is still open: returns 502 connection limit.
    // Without the fix, poster #2 stays stuck because `!retried_stale` blocks
    // taking Conn #1 from the pool after poster #1 finishes.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let conn_num = Arc::new(AtomicUsize::new(0));
    let conn_num_s = Arc::clone(&conn_num);
    let active = Arc::new(AtomicUsize::new(0));
    let active_s = Arc::clone(&active);
    let reject_new = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let reject_new_s = Arc::clone(&reject_new);
    let wake = Arc::new(Notify::new());
    let srv = tokio::spawn(async move {
        loop {
            let Ok((sock, _)) = listener.accept().await else {
                break;
            };
            let n = conn_num_s.fetch_add(1, Ordering::SeqCst) + 1;
            let active_c = Arc::clone(&active_s);
            let reject_c = Arc::clone(&reject_new_s);
            tokio::spawn(async move {
                let mut reader = BufReader::new(sock);
                if n >= 3 && reject_c.load(Ordering::SeqCst) {
                    let _ = reader
                        .get_mut()
                        .write_all(b"502 connection limit (1) reached\r\n")
                        .await;
                    return;
                }
                active_c.fetch_add(1, Ordering::SeqCst);
                let _ = reader.get_mut().write_all(b"200 ready\r\n").await;
                let mut line = Vec::new();
                while reader.read_until(b'\n', &mut line).await.unwrap_or(0) > 0 {
                    let cmd = String::from_utf8_lossy(&line).trim().to_ascii_uppercase();
                    line.clear();
                    if cmd.starts_with("AUTHINFO USER") {
                        let _ = reader.get_mut().write_all(b"381 pass\r\n").await;
                    } else if cmd.starts_with("AUTHINFO PASS") {
                        let _ = reader.get_mut().write_all(b"281 ok\r\n").await;
                    } else if cmd == "CAPABILITIES" {
                        let _ = reader
                            .get_mut()
                            .write_all(b"101 caps\r\nVERSION 2\r\nPOST\r\n.\r\n")
                            .await;
                    } else if cmd == "POST" {
                        if n == 2 {
                            // Fail stale socket and lock out any brand-new
                            // connections so poster #2 MUST reuse Conn #1 from
                            // the pool after poster #1 finishes.
                            reject_c.store(true, Ordering::SeqCst);
                            let _ = reader.get_mut().write_all(b"480 expired\r\n").await;
                            continue;
                        }
                        let _ = reader.get_mut().write_all(b"340 send\r\n").await;
                        loop {
                            line.clear();
                            if reader.read_until(b'\n', &mut line).await.unwrap_or(0) == 0 {
                                break;
                            }
                            if line == b".\r\n" {
                                break;
                            }
                        }
                        let _ = reader.get_mut().write_all(b"240 ok\r\n").await;
                        line.clear();
                    } else if cmd == "QUIT" {
                        let _ = reader.get_mut().write_all(b"205 bye\r\n").await;
                        break;
                    }
                }
                active_c.fetch_sub(1, Ordering::SeqCst);
            });
        }
    });

    let cfg_nntp =
        NntpConfig::new("127.0.0.1", addr.port(), false).with_credentials("u", Secret::new("p"));
    let pool = Arc::new(NntpPool::new());
    let healthy = reborn_nntp::NntpConnection::connect(&cfg_nntp)
        .await
        .unwrap();
    let stale = reborn_nntp::NntpConnection::connect(&cfg_nntp)
        .await
        .unwrap();
    pool.put(&cfg_nntp, healthy, 2).await;
    pool.put(&cfg_nntp, stale, 2).await;

    let origin = HttpOrigin::start().await;
    let size = SEG * 6;
    origin.add("six.bin", FileSpec::new(size, 55));
    let e = Engine::new(
        EngineConfig {
            segment_size: SEG,
            nntp_connections: 2,
            newsgroups: vec!["alt.binaries.test".into()],
            par2: Par2Config::disabled(),
            backoff_base: Duration::from_millis(20),
            backoff_max: Duration::from_millis(100),
            ..Default::default()
        },
        cfg_nntp,
        CheckpointStore::open_in_memory().unwrap(),
        Arc::new(Limits::unlimited()),
    )
    .unwrap()
    .with_pool(Arc::clone(&pool));

    let p = Arc::new(Progress::default());
    let out = tokio::time::timeout(
        Duration::from_secs(10),
        transfer_job(
            &e,
            "job-stale-502",
            vec![input(&origin, "six.bin", size, "f-stale-502")],
            &TransferControl::new(),
            std::slice::from_ref(&p),
        ),
    )
    .await
    .expect("poster must reuse healthy pooled connection instead of deadlocking")
    .unwrap();
    assert_eq!(out.files[0].posted, 6);
    drop(wake);
    pool.close_all().await;
    srv.abort();
}

#[tokio::test]
async fn unconfirmed_segment_inside_prefix_is_reconciled() {
    use reborn_transfer::checkpoint::{FileRecord, FileStatus, SegmentRecord};

    let origin = HttpOrigin::start().await;
    let m = MockNntp::start(MockNntpConfig::default()).await;
    let size = SEG * 3;
    origin.add("partial.bin", FileSpec::new(size, 77));
    let store = CheckpointStore::open_in_memory().unwrap();

    // Seed a file whose `confirmed_contiguous` claims 2, while segment 1 is
    // still `planned` (defense-in-depth check in `read_loop`).
    let rec = FileRecord {
        file_id: "f-prefix".into(),
        job_id: "job-prefix".into(),
        file_index: 0,
        original_name: "partial.bin".into(),
        original_path: vec![],
        publish_name: "pub-prefix.bin".into(),
        size,
        segment_size: SEG,
        total_segments: 3,
        validators: None,
        confirmed_contiguous: 0,
        sha_state: None,
        crc_state: None,
        sha256: None,
        sample_hash: None,
        status: FileStatus::InProgress,
        resets: 0,
        media_info: None,
    };
    store.get_or_create_file(&rec).unwrap();
    let seg0_bytes = synthetic::bytes(77, 0, SEG as usize);
    let seg1_bytes = synthetic::bytes(77, SEG, SEG as usize);
    let seg0 = SegmentRecord {
        idx: 0,
        message_id: "seg0@example.test".into(),
        offset: 0,
        len: SEG,
        crc32: crc32fast::hash(&seg0_bytes),
        article_bytes: None,
        confirmed: false,
    };
    let seg1 = SegmentRecord {
        idx: 1,
        message_id: "seg1@example.test".into(),
        offset: SEG,
        len: SEG,
        crc32: crc32fast::hash(&seg1_bytes),
        article_bytes: None,
        confirmed: false,
    };
    store.plan_segment("f-prefix", &seg0).unwrap();
    store.plan_segment("f-prefix", &seg1).unwrap();
    store.confirm_segment("f-prefix", 0, SEG + 100).unwrap();
    // Force `confirmed_contiguous = 2` while segment 1 is still unconfirmed.
    let mut sha = reborn_core::ResumableSha256::new();
    sha.update(&seg0_bytes);
    sha.update(&seg1_bytes);
    let mut crc = crc32fast::Hasher::new();
    crc.update(&seg0_bytes);
    crc.update(&seg1_bytes);
    store
        .advance_checkpoint("f-prefix", 2, &sha.snapshot(), crc.finalize())
        .unwrap();

    let e = Engine::new(
        EngineConfig {
            segment_size: SEG,
            nntp_connections: 2,
            newsgroups: vec!["alt.binaries.test".into()],
            par2: Par2Config::disabled(),
            ..Default::default()
        },
        nntp_cfg(&m),
        store,
        Arc::new(Limits::unlimited()),
    )
    .unwrap();

    let out = transfer_job(
        &e,
        "job-prefix",
        vec![input(&origin, "partial.bin", size, "f-prefix")],
        &TransferControl::new(),
        &[Arc::new(Progress::default())],
    )
    .await
    .unwrap();
    assert_eq!(out.files[0].record.status, FileStatus::Complete);
    // Segments 1 and 2 must both have been posted (segment 0 was confirmed).
    assert_eq!(out.files[0].posted, 2);
}

fn synthetic_mkv_with_trailing_tags(cluster_bytes: usize) -> Vec<u8> {
    fn enc_id(id: u32) -> Vec<u8> {
        let b = id.to_be_bytes();
        let i = b.iter().position(|&x| x != 0).unwrap_or(3);
        b[i..].to_vec()
    }
    fn enc_sz(len: usize) -> Vec<u8> {
        for w in 1usize..=8 {
            if (len as u64) <= (1u64 << (7 * w)) - 2 {
                let v = (1u64 << (7 * w)) | (len as u64);
                return (0..w)
                    .map(|i| ((v >> (8 * (w - 1 - i))) & 0xFF) as u8)
                    .collect();
            }
        }
        unreachable!()
    }
    fn elem(id: u32, payload: &[u8]) -> Vec<u8> {
        [enc_id(id), enc_sz(payload.len()), payload.to_vec()].concat()
    }

    let ebml = elem(0x1A45_DFA3, &elem(0x4282, b"matroska"));
    let info_body = [
        elem(0x7BA9, b"Secret.Release.Title.2026-GRP"),
        elem(0x4D80, b"libebml v1.4.5"),
        elem(0x5741, b"mkvmerge v86.0"),
        elem(0x73A4, &[0xAB; 16]),
    ]
    .concat();
    let info_crc = crc32fast::hash(&info_body);
    let info = elem(
        0x1549_A966,
        &[elem(0xBF, &info_crc.to_le_bytes()), info_body].concat(),
    );
    let cluster = elem(0x1F43_B675, &vec![0x5Au8; cluster_bytes]);
    let simple_tag = elem(
        0x67C8,
        &[
            elem(0x45A3, b"ENCODER"),
            elem(0x4487, b"SecretMuxer-TrailingTag-999"),
        ]
        .concat(),
    );
    let tag = elem(0x7373, &simple_tag);
    let tags = elem(0x1254_C367, &tag);
    let seg_body = [info, cluster, tags].concat();
    [ebml, elem(0x1853_8067, &seg_body)].concat()
}

#[tokio::test]
async fn mkv_sanitization_survives_premature_eof_and_reopen() {
    use reborn_providers::{ByteSource, OpenedStream, SourceError, Validators};
    use std::sync::atomic::AtomicUsize;

    struct DroppingSource {
        data: Vec<u8>,
        /// Cut points (byte offsets) where the stream ends early once.
        cuts: Vec<usize>,
        opens: AtomicUsize,
    }
    #[async_trait::async_trait]
    impl ByteSource for DroppingSource {
        async fn open(&self, offset: u64) -> Result<OpenedStream, SourceError> {
            let n = self.opens.fetch_add(1, Ordering::SeqCst);
            let start = (offset as usize).min(self.data.len());
            let end = self
                .cuts
                .get(n)
                .copied()
                .map(|c| c.clamp(start, self.data.len()))
                .unwrap_or(self.data.len());
            let chunks: Vec<Result<bytes::Bytes, SourceError>> = self.data[start..end]
                .chunks(16_384)
                .map(|c| Ok(bytes::Bytes::copy_from_slice(c)))
                .collect();
            Ok(OpenedStream {
                start_offset: start as u64,
                range_supported: true,
                validators: Validators {
                    size: Some(self.data.len() as u64),
                    ..Default::default()
                },
                name_hints: Default::default(),
                stream: Box::pin(futures::stream::iter(chunks)),
            })
        }
    }

    let mkv = synthetic_mkv_with_trailing_tags(200_000);
    // Cut 1: right inside the Info element (~60 bytes in).
    // Cut 2: partway through the Cluster before trailing Tags.
    let src = Arc::new(DroppingSource {
        data: mkv.clone(),
        cuts: vec![60, 120_000],
        opens: AtomicUsize::new(0),
    });

    let m = MockNntp::start(MockNntpConfig::default()).await;
    let e = engine(&m, CheckpointStore::open_in_memory().unwrap());
    let out = transfer_job(
        &e,
        "job-mkv-drop",
        vec![FileInput {
            file_id: "mkv-drop-1".into(),
            job_id: "job-mkv-drop".into(),
            file_index: 0,
            file_count: 1,
            original_name: "Secret.Release.2026.mkv".into(),
            path: vec![],
            size: mkv.len() as u64,
            source: src.clone(),
        }],
        &TransferControl::new(),
        &[Arc::new(Progress::default())],
    )
    .await
    .unwrap();
    assert!(src.opens.load(Ordering::SeqCst) >= 3);

    let mut rebuilt = Vec::new();
    let d = download_file(&nntp_cfg(&m), &out.nzb.files[0], Some(&mut rebuilt))
        .await
        .unwrap();
    assert_eq!(rebuilt.len(), mkv.len());
    assert_eq!(d.sha256, out.manifest.files[0].sha256);
    let text = String::from_utf8_lossy(&rebuilt);
    assert!(!text.contains("Secret.Release.Title"));
    assert!(!text.contains("mkvmerge"));
    assert!(!text.contains("SecretMuxer-TrailingTag"));
}

#[tokio::test]
async fn mkv_resume_from_checkpoint_sanitizes_trailing_tags() {
    use reborn_providers::{ByteSource, OpenedStream, SourceError, Validators};

    struct SlowMemSource {
        data: Vec<u8>,
        delay: Duration,
    }
    #[async_trait::async_trait]
    impl ByteSource for SlowMemSource {
        async fn open(&self, offset: u64) -> Result<OpenedStream, SourceError> {
            let start = (offset as usize).min(self.data.len());
            let delay = self.delay;
            let pieces: Vec<bytes::Bytes> = self.data[start..]
                .chunks(32_768)
                .map(bytes::Bytes::copy_from_slice)
                .collect();
            let stream = futures::stream::unfold(pieces.into_iter(), move |mut it| async move {
                let next = it.next()?;
                if !delay.is_zero() {
                    tokio::time::sleep(delay).await;
                }
                Some((Ok(next), it))
            });
            Ok(OpenedStream {
                start_offset: start as u64,
                range_supported: true,
                validators: Validators {
                    size: Some(self.data.len() as u64),
                    ..Default::default()
                },
                name_hints: Default::default(),
                stream: Box::pin(stream),
            })
        }
    }

    let mkv = synthetic_mkv_with_trailing_tags(1_200_000);
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("mkv_resume.db");
    let m = MockNntp::start(MockNntpConfig::default()).await;

    // First run: cancel once at least 3 segments are confirmed.
    {
        let e = engine(&m, CheckpointStore::open(&db).unwrap());
        let ctl = TransferControl::new();
        let p = Arc::new(Progress::default());
        let c2 = ctl.clone();
        let p2 = Arc::clone(&p);
        tokio::spawn(async move {
            while p2.segments_confirmed.load(Ordering::Relaxed) < 3 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            c2.cancel();
        });
        let r = transfer_job(
            &e,
            "job-mkv-res",
            vec![FileInput {
                file_id: "mkv-res-1".into(),
                job_id: "job-mkv-res".into(),
                file_index: 0,
                file_count: 1,
                original_name: "Resumed.Film.2026.mkv".into(),
                path: vec![],
                size: mkv.len() as u64,
                source: Arc::new(SlowMemSource {
                    data: mkv.clone(),
                    delay: Duration::from_millis(15),
                }),
            }],
            &ctl,
            &[p],
        )
        .await;
        assert!(matches!(r, Err(TransferError::Cancelled)), "{r:?}");
    }
    let first_posts = m.state.posts_accepted.load(Ordering::SeqCst);
    assert!(first_posts >= 3);

    // Resume: confirmed segments are skipped (not re-posted) and trailing Tags
    // are still sanitized.
    let e2 = engine(&m, CheckpointStore::open(&db).unwrap());
    let out = transfer_job(
        &e2,
        "job-mkv-res",
        vec![FileInput {
            file_id: "mkv-res-1".into(),
            job_id: "job-mkv-res".into(),
            file_index: 0,
            file_count: 1,
            original_name: "Resumed.Film.2026.mkv".into(),
            path: vec![],
            size: mkv.len() as u64,
            source: Arc::new(SlowMemSource {
                data: mkv.clone(),
                delay: Duration::ZERO,
            }),
        }],
        &TransferControl::new(),
        &[Arc::new(Progress::default())],
    )
    .await
    .unwrap();
    assert!(out.files[0].skipped >= 3);
    assert_eq!(m.state.duplicates_rejected.load(Ordering::SeqCst), 0);

    let mut rebuilt = Vec::new();
    let d = download_file(&nntp_cfg(&m), &out.nzb.files[0], Some(&mut rebuilt))
        .await
        .unwrap();
    assert_eq!(rebuilt.len(), mkv.len());
    assert_eq!(d.sha256, out.manifest.files[0].sha256);
    let text = String::from_utf8_lossy(&rebuilt);
    assert!(!text.contains("Secret.Release.Title"));
    assert!(!text.contains("SecretMuxer-TrailingTag"));
}
