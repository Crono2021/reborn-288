use reborn_core::{ByteSize, Secret};
use reborn_nzb::Nzb;
use reborn_providers::net_guard::NetPolicy;
use reborn_testkit::alldebrid_mock::{AllDebridMock, MOCK_API_KEY, MockLink};
use reborn_testkit::http_origin::{FileSpec, HttpOrigin};
use reborn_testkit::nntp_server::{MockNntp, MockNntpConfig};
use reborn_testkit::synthetic;
use reborn_transfer::TransferControl;
use reborn_worker::runner::Overrides;
use reborn_worker::schedule::Availability;
use reborn_worker::secrets::{MemorySecretStore, SecretStore, names};
use reborn_worker::*;
use std::sync::Arc;
use std::time::Duration;

struct Env {
    _dir: tempfile::TempDir,
    ad: AllDebridMock,
    origin: HttpOrigin,
    nntp: MockNntp,
    ctx: WorkerContext,
}

async fn env(schedule: schedule::SchedulePolicy) -> Env {
    let dir = tempfile::tempdir().unwrap();
    let ad = AllDebridMock::start().await;
    let origin = HttpOrigin::start().await;
    let nntp = MockNntp::start(MockNntpConfig::default()).await;
    let mut cfg = WorkerConfig::default();
    cfg.usenet_profiles.push(UsenetProfile {
        name: "main".into(),
        host: "127.0.0.1".into(),
        port: nntp.addr.port(),
        tls: false,
        username: Some("user".into()),
        max_connections: 3,
        usage_percent: 100,
        newsgroups: vec!["alt.binaries.test".into()],
        segment_size: ByteSize(100_000),
        ca_pem: None,
        role: None,
        enabled: true,
    });
    cfg.active_usenet_profile = Some("main".into());
    cfg.schedule = schedule;
    cfg.limits.buffer_budget = ByteSize(4 * 1024 * 1024);
    let secrets = Arc::new(MemorySecretStore::default());
    secrets
        .set(names::ALLDEBRID_API_KEY, &Secret::new(MOCK_API_KEY))
        .unwrap();
    secrets
        .set(&names::usenet_password("main"), &Secret::new("pass"))
        .unwrap();
    let mut ctx = WorkerContext::open(Paths::under(dir.path()), cfg, secrets).unwrap();
    ctx.overrides = Overrides {
        alldebrid_base_url: Some(ad.base_url()),
        policy: NetPolicy::LOCAL_TESTING,
        retry_base: Duration::from_millis(10),
        schedule_tick: Duration::from_millis(50),
    };
    Env {
        _dir: dir,
        ad,
        origin,
        nntp,
        ctx,
    }
}

#[tokio::test]
async fn link_to_nzb_on_disk() {
    let e = env(Default::default()).await;
    let url = e.origin.add("f", FileSpec::new(777_777, 3));
    e.ad.add_link(
        "https://hoster.example/abc",
        MockLink {
            filename: "Holiday.mp4".into(),
            size: 777_777,
            download_urls: vec![url],
            delayed_polls: 0,
            error: None,
        },
    );
    assert!(runner::check_alldebrid(&e.ctx).await.unwrap().is_premium);
    let chk = runner::check_usenet(&e.ctx).await.unwrap();
    assert_eq!(chk.posting_allowed, Some(true));

    let r = e
        .ctx
        .run_link(
            "https://hoster.example/abc",
            &TransferControl::new(),
            None,
            3,
        )
        .await
        .unwrap();
    let xml = std::fs::read_to_string(&r.nzb_path).unwrap();
    assert!(!xml.contains("Holiday"));
    let manifest = std::fs::read_to_string(&r.manifest_path).unwrap();
    assert!(manifest.contains("Holiday.mp4"));
    let nzb = Nzb::parse(xml.as_bytes()).unwrap();
    let nntp = e.ctx.nntp_config(e.ctx.profile().unwrap()).unwrap();
    let d = reborn_transfer::verify::download_file(&nntp, &nzb.files[0], None)
        .await
        .unwrap();
    assert_eq!(d.sha256, synthetic::sha256_hex(3, 777_777));
    // usage was accounted and persisted
    let usage = std::fs::read_to_string(e.ctx.paths.counters_file()).unwrap();
    assert!(usage.contains("uploaded_today"));
    // second run of the same link is idempotent (same job, no new posts)
    let posts = e.nntp.article_count();
    let r2 = e
        .ctx
        .run_link(
            "https://hoster.example/abc",
            &TransferControl::new(),
            None,
            3,
        )
        .await
        .unwrap();
    assert_eq!(r2.job_id, r.job_id);
    assert_eq!(e.nntp.article_count(), posts);
}

#[tokio::test]
async fn quota_pauses_transfer_until_reset() {
    let policy = schedule::SchedulePolicy {
        daily_download_limit: Some(ByteSize(300_000)),
        ..Default::default()
    };
    let e = env(policy).await;
    let mut spec = FileSpec::new(1_000_000, 4);
    spec.throttle_bps = 2_000_000;
    let url = e.origin.add("q", spec);
    e.ad.add_link(
        "https://hoster.example/q",
        MockLink {
            filename: "q.bin".into(),
            size: 1_000_000,
            download_urls: vec![url],
            delayed_polls: 0,
            error: None,
        },
    );
    let ctx = Arc::new(e.ctx);
    let c2 = Arc::clone(&ctx);
    let ctl = TransferControl::new();
    let ctl2 = ctl.clone();
    let h = tokio::spawn(async move {
        c2.run_link("https://hoster.example/q", &ctl2, None, 3)
            .await
    });
    // wait until the quota pauses the transfer
    let mut paused = false;
    for _ in 0..200 {
        tokio::time::sleep(Duration::from_millis(20)).await;
        if ctl.is_paused() {
            paused = true;
            break;
        }
    }
    assert!(paused, "quota must pause the transfer");
    assert!(matches!(
        ctx.availability().await,
        Availability::QuotaReached { .. }
    ));
    // simulate the new day: reset counters → supervisor resumes
    ctx.scheduler.lock().await.counters.day = None;
    ctx.scheduler.lock().await.policy.daily_download_limit = None;
    let r = tokio::time::timeout(Duration::from_secs(20), h)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(
        r.outcome.files[0].record.sha256.as_deref(),
        Some(synthetic::sha256_hex(4, 1_000_000).as_str())
    );
    drop(e.nntp);
}

#[tokio::test]
async fn missing_configuration_is_reported() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = WorkerContext::open(
        Paths::under(dir.path()),
        WorkerConfig::default(),
        Arc::new(MemorySecretStore::default()),
    )
    .unwrap();
    assert!(matches!(
        ctx.alldebrid(),
        Err(WorkerError::NotConfigured(_))
    ));
    assert!(matches!(ctx.profile(), Err(WorkerError::NotConfigured(_))));
}

#[tokio::test]
async fn bad_alldebrid_key_stops_worker() {
    let e = env(Default::default()).await;
    e.ctx
        .secrets
        .set(names::ALLDEBRID_API_KEY, &Secret::new("bad"))
        .unwrap();
    let err = e
        .ctx
        .run_link("https://hoster.example/x", &TransferControl::new(), None, 3)
        .await
        .unwrap_err();
    assert!(err.is_account_problem(), "{err:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_transfer_at_a_time_by_default() {
    let e = env(Default::default()).await;
    assert_eq!(e.ctx.config.limits.max_concurrent_jobs, 1);
    for (i, link) in ["https://hoster.example/s1", "https://hoster.example/s2"]
        .iter()
        .enumerate()
    {
        let mut spec = FileSpec::new(800_000, 50 + i as u64);
        spec.throttle_bps = 1_000_000;
        let url = e.origin.add(&format!("s{i}"), spec);
        e.ad.add_link(
            link,
            MockLink {
                filename: format!("s{i}.bin"),
                size: 800_000,
                download_urls: vec![url],
                delayed_polls: 0,
                error: None,
            },
        );
    }
    let ctx = Arc::new(e.ctx);
    let (o1, o2) = (
        Arc::new(runner::RunObserver::default()),
        Arc::new(runner::RunObserver::default()),
    );
    let (c1, c2) = (Arc::clone(&ctx), Arc::clone(&ctx));
    let (p1, p2) = (Arc::clone(&o1), Arc::clone(&o2));
    let h1 = tokio::spawn(async move {
        c1.run_link(
            "https://hoster.example/s1",
            &TransferControl::new(),
            Some(p1),
            3,
        )
        .await
    });
    tokio::time::sleep(Duration::from_millis(200)).await;
    let h2 = tokio::spawn(async move {
        c2.run_link(
            "https://hoster.example/s2",
            &TransferControl::new(),
            Some(p2),
            3,
        )
        .await
    });
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(
        o2.queued.load(std::sync::atomic::Ordering::Relaxed),
        "second transfer waits for a free slot"
    );
    assert_eq!(o2.totals().bytes_downloaded, 0);
    h1.await.unwrap().unwrap();
    h2.await.unwrap().unwrap();
    assert!(!o2.queued.load(std::sync::atomic::Ordering::Relaxed));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn changed_source_is_restarted_once_with_fresh_ids() {
    let e = env(Default::default()).await;
    let size = 1_500_000;
    let mut spec = FileSpec::new(size, 61);
    spec.throttle_bps = 1_000_000;
    spec.etag = None;
    let url = e.origin.add("ch", spec);
    e.ad.add_link(
        "https://hoster.example/ch",
        MockLink {
            filename: "ch.bin".into(),
            size,
            download_urls: vec![url],
            delayed_polls: 0,
            error: None,
        },
    );
    let ctx = Arc::new(e.ctx);
    let ctl = TransferControl::new();
    let obs = Arc::new(runner::RunObserver::default());
    let (c2, ctl2, o2) = (Arc::clone(&ctx), ctl.clone(), Arc::clone(&obs));
    let h = tokio::spawn(async move {
        c2.run_link("https://hoster.example/ch", &ctl2, Some(o2), 1)
            .await
    });
    while obs.totals().segments_confirmed < 4 {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    ctl.cancel();
    assert!(h.await.unwrap().is_err());
    // same size, different content on the server
    e.origin.update("ch", |s| {
        s.seed = 62;
        s.throttle_bps = 0;
    });
    let r = ctx
        .run_link(
            "https://hoster.example/ch",
            &TransferControl::new(),
            None,
            3,
        )
        .await
        .unwrap();
    assert_eq!(
        r.outcome.files[0].record.sha256.as_deref(),
        Some(synthetic::sha256_hex(62, size).as_str())
    );
    assert_eq!(r.outcome.files[0].record.resets, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn wrong_announced_size_uses_the_server_size() {
    // AllDebrid metadata says 42 bytes; the download server has the real file.
    let e = env(Default::default()).await;
    let size = 650_000;
    let url = e.origin.add("ws", FileSpec::new(size, 71));
    e.ad.add_link(
        "https://hoster.example/ws",
        MockLink {
            filename: "ws.bin".into(),
            size: 42,
            download_urls: vec![url],
            delayed_polls: 0,
            error: None,
        },
    );
    let obs = Arc::new(runner::RunObserver::default());
    let r = e
        .ctx
        .run_link(
            "https://hoster.example/ws",
            &TransferControl::new(),
            Some(Arc::clone(&obs)),
            3,
        )
        .await
        .unwrap();
    let rec = &r.outcome.files[0].record;
    assert_eq!(rec.size, size);
    assert_eq!(
        rec.sha256.as_deref(),
        Some(synthetic::sha256_hex(71, size).as_str())
    );
    // every NNTP connection was closed and counted back down
    assert_eq!(obs.totals().connections_open, 0);
    // the coordinator is told the corrected size
    assert_eq!(
        obs.files.lock().unwrap().clone(),
        vec![("ws.bin".to_string(), Some(size))]
    );
    // the posted file is downloadable and intact
    let xml = std::fs::read_to_string(&r.nzb_path).unwrap();
    let nzb = Nzb::parse(xml.as_bytes()).unwrap();
    let nntp = e.ctx.nntp_config(e.ctx.profile().unwrap()).unwrap();
    let d = reborn_transfer::verify::download_file(&nntp, &nzb.files[0], None)
        .await
        .unwrap();
    assert_eq!(d.sha256, synthetic::sha256_hex(71, size));
}

#[tokio::test]
async fn local_files_to_nzb_in_memory_and_named_manifest() {
    use reborn_worker::local_upload::{LocalFile, LocalJob, LocalUploadState, LocalUploads};
    let e = env(Default::default()).await;
    let src = tempfile::tempdir().unwrap();
    let video = src.path().join("dark.s02e08.1080p.mkv");
    std::fs::write(&video, synthetic::bytes(7, 0, 345_678)).unwrap();
    let subs = src.path().join("dark.s02e08.es.srt");
    std::fs::write(&subs, b"1\n00:00:01,000 --> 00:00:02,000\nHola\n").unwrap();
    let folder = vec!["Dark (2017)".to_string(), "Temporada 2".to_string()];
    let job = LocalJob {
        title: "Dark (2017) - S02E08 - Fin y principio".into(),
        files: vec![
            LocalFile {
                path: video.clone(),
                name: "Dark (2017) - S02E08 - Fin y principio.mkv".into(),
                folder: folder.clone(),
                remote: None,
            },
            LocalFile {
                path: subs.clone(),
                name: "Dark (2017) - S02E08 - Fin y principio.spa.srt".into(),
                folder: folder.clone(),
                remote: None,
            },
        ],
        account: None,
        metadata: None,
        fresh: None,
        remote: None,
    };

    let r = e
        .ctx
        .run_local(&job, &TransferControl::new(), None, 3)
        .await
        .unwrap();
    assert_eq!(
        r.manifest_path.file_name().unwrap(),
        "Dark (2017) - S02E08 - Fin y principio.manifest.json"
    );
    // published names stay random: the NZB never carries the title
    let xml = &r.nzb_xml;
    assert!(!xml.contains("Dark") && !xml.contains("dark"));
    let manifest: reborn_transfer::naming::Manifest =
        serde_json::from_slice(&std::fs::read(&r.manifest_path).unwrap()).unwrap();
    assert_eq!(manifest.files.len(), 2);
    assert_eq!(
        manifest.files[0].original_name,
        "Dark (2017) - S02E08 - Fin y principio.mkv"
    );
    assert_eq!(manifest.files[0].path, folder);
    assert_eq!(manifest.files[0].sha256, synthetic::sha256_hex(7, 345_678));
    let nzb = Nzb::parse(xml.as_bytes()).unwrap();
    let nntp = e.ctx.nntp_config(e.ctx.profile().unwrap()).unwrap();
    let video_entry = nzb
        .files
        .iter()
        .find(|f| f.subject.contains(&manifest.files[0].publish_name))
        .unwrap();
    let d = reborn_transfer::verify::download_file(&nntp, video_entry, None)
        .await
        .unwrap();
    assert_eq!(d.sha256, synthetic::sha256_hex(7, 345_678));

    // the same files again: same job, nothing posted twice
    let posts = e.nntp.article_count();
    let r2 = e
        .ctx
        .run_local(&job, &TransferControl::new(), None, 3)
        .await
        .unwrap();
    assert_eq!(r2.job_id, r.job_id);
    assert_eq!(r2.manifest_path, r.manifest_path);
    assert_eq!(e.nntp.article_count(), posts);

    // Interrupt a durable queued job before it can acquire a transfer slot.
    // Reopening the queue resumes the job with the same completed checkpoints.
    let ctx = Arc::new(e.ctx);
    let queue_path = ctx.paths.data_dir.join("local_uploads.json");
    let slot = ctx.job_slots.acquire().await.unwrap();
    let uploads = Arc::new(LocalUploads::open(&queue_path).unwrap());
    let id = uploads.start(Arc::clone(&ctx), job.clone()).unwrap();
    assert_eq!(id, r.job_id);
    uploads.preserve_for_restart();
    assert!(uploads.wait_stopped(Duration::from_secs(5)).await);
    drop(uploads);
    drop(slot);
    let uploads = Arc::new(LocalUploads::open(&queue_path).unwrap());
    assert_eq!(uploads.list()[0].state, LocalUploadState::Queued);
    uploads.resume_pending(ctx.clone());
    assert!(uploads.wait_idle(Duration::from_secs(30)).await);
    assert_eq!(e.nntp.article_count(), posts);
    let list = uploads.list();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].state, LocalUploadState::Done, "{:?}", list[0].error);
    assert_eq!(list[0].total_bytes, 345_678 + 37);
    assert!(
        list[0]
            .manifest_path
            .as_deref()
            .unwrap()
            .ends_with("Fin y principio.manifest.json")
    );
    assert!(list[0].nzb_available);
    let xml = uploads.nzb(&id).unwrap();
    Nzb::parse(xml.as_bytes()).unwrap();
    let durable_queue = std::fs::read_to_string(queue_path).unwrap();
    assert!(!durable_queue.contains("<nzb"));
    assert!(
        ctx.output_dir().read_dir().unwrap().all(|entry| entry
            .unwrap()
            .path()
            .extension()
            .unwrap()
            != "nzb")
    );
    assert!(uploads.dismiss(&id));
    assert!(uploads.list().is_empty());

    // with one chosen account: its own job, posted with that account
    let mut chosen = job.clone();
    chosen.account = Some("main".into());
    let id2 = uploads.start(Arc::clone(&ctx), chosen.clone()).unwrap();
    assert_ne!(id2, id);
    assert!(uploads.wait_idle(Duration::from_secs(30)).await);
    let list = uploads.list();
    assert_eq!(list[0].state, LocalUploadState::Done, "{:?}", list[0].error);
    assert_eq!(list[0].account.as_deref(), Some("main"));
    // an account that is not an upload account is refused before starting
    chosen.account = Some("missing".into());
    assert!(matches!(
        uploads.start(Arc::clone(&ctx), chosen),
        Err(WorkerError::NotConfigured(_))
    ));
}

#[tokio::test]
async fn local_upload_needs_an_upload_account() {
    use reborn_worker::local_upload::{LocalFile, LocalJob, LocalUploads};
    let dir = tempfile::tempdir().unwrap();
    let f = dir.path().join("a.mkv");
    std::fs::write(&f, b"data").unwrap();
    let ctx = WorkerContext::open(
        Paths::under(dir.path()),
        WorkerConfig::default(),
        Arc::new(MemorySecretStore::default()),
    )
    .unwrap();
    let job = LocalJob {
        title: "A".into(),
        files: vec![LocalFile {
            path: f,
            name: "A.mkv".into(),
            folder: vec![],
            remote: None,
        }],
        account: None,
        metadata: None,
        fresh: None,
        remote: None,
    };
    let err = Arc::new(LocalUploads::default())
        .start(Arc::new(ctx), job)
        .unwrap_err();
    assert!(matches!(err, WorkerError::NotConfigured(_)));
}

#[tokio::test]
async fn coordinated_worker_leaves_jobs_queued_when_upload_accounts_are_disabled() {
    use reborn_testkit::coordinator_mock::CoordinatorMock;
    use reborn_worker::coordinated::{
        CoordinatorClient, LoopTiming, UpdateHooks, run_loop_with_updates,
    };
    use std::sync::atomic::{AtomicBool, Ordering};
    use tokio_util::sync::CancellationToken;

    let coordinator = CoordinatorMock::start().await;
    coordinator.enqueue("https://hoster.example/queued");
    let (_, token) = coordinator.register_worker("desktop");
    let client = Arc::new(CoordinatorClient::new(&coordinator.url, Secret::new(token)).unwrap());
    let mut e = env(Default::default()).await;
    e.ctx.config.usenet_profiles[0].enabled = false;
    let parked = Arc::new(AtomicBool::new(false));
    let stop = CancellationToken::new();
    let task = tokio::spawn(run_loop_with_updates(
        Arc::new(e.ctx),
        client.clone(),
        stop.clone(),
        LoopTiming::default(),
        None,
        UpdateHooks {
            parked: Some(parked.clone()),
            ..Default::default()
        },
    ));

    tokio::time::timeout(Duration::from_secs(5), async {
        while !parked.load(Ordering::Acquire) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let overview = client.overview().await.unwrap();
    assert_eq!(overview.jobs_pending, 1);
    assert_eq!(overview.jobs_active, 0);
    stop.cancel();
    task.await.unwrap().unwrap();
}

#[tokio::test]
async fn local_upload_checks_duplicates_and_delivers_from_memory() {
    use reborn_protocol::LocalPublicationConfidence;
    use reborn_testkit::coordinator_mock::CoordinatorMock;
    use reborn_worker::local_upload::{
        LocalFile, LocalJob, LocalMediaKind, LocalMediaMetadata, LocalPublicationStatus,
        LocalUploadState, LocalUploads,
    };

    let coordinator = CoordinatorMock::start().await;
    let (worker_id, token) = coordinator.register_worker("desktop");
    let mut e = env(Default::default()).await;
    e.ctx.config.coordinator.enabled = true;
    e.ctx.config.coordinator.url = Some(coordinator.url.clone());
    e.ctx.config.coordinator.worker_id = Some(worker_id);
    e.ctx
        .secrets
        .set(names::COORDINATOR_TOKEN, &Secret::new(token))
        .unwrap();
    let ctx = Arc::new(e.ctx);
    let uploads = Arc::new(LocalUploads::default());
    let src = tempfile::tempdir().unwrap();
    let bytes = synthetic::bytes(41, 0, 333_444);
    let path = src.path().join("input.mkv");
    std::fs::write(&path, &bytes).unwrap();
    let metadata = LocalMediaMetadata {
        kind: LocalMediaKind::Tv,
        tmdb_id: Some(70523),
        tvdb_id: Some(334824),
        season: Some(2),
        episodes: vec![8],
    };
    let job = LocalJob {
        title: "Dark (2017) - S02E08".into(),
        files: vec![LocalFile {
            path,
            name: "Dark - S02E08.mkv".into(),
            folder: vec!["Dark (2017)".into(), "Temporada 2".into()],
            remote: None,
        }],
        account: None,
        metadata: Some(metadata.clone()),
        fresh: None,
        remote: None,
    };

    // Both endpoints are absent on the older coordinator.
    let id = uploads.start(ctx.clone(), job.clone()).unwrap();
    assert!(uploads.wait_idle(Duration::from_secs(30)).await);
    let first = &uploads.list()[0];
    assert_eq!(first.state, LocalUploadState::Done);
    assert_eq!(first.coordinator, Some(LocalPublicationStatus::Unsupported));
    assert!(
        first
            .warnings
            .iter()
            .any(|w| w == "duplicate_check_unsupported")
    );
    let xml = uploads.nzb(&id).unwrap();
    Nzb::parse(xml.as_bytes()).unwrap();
    assert!(coordinator.local_publications().is_empty());

    // Re-queueing can deliver the NZB after the coordinator is upgraded.
    coordinator.enable_local_uploads();
    let posts = e.nntp.article_count();
    assert_eq!(uploads.start(ctx.clone(), job.clone()).unwrap(), id);
    assert!(uploads.wait_idle(Duration::from_secs(30)).await);
    let delivered = &uploads.list()[0];
    assert_eq!(
        delivered.coordinator,
        Some(LocalPublicationStatus::Submitted)
    );
    assert!(uploads.nzb(&id).is_none());
    assert_eq!(e.nntp.article_count(), posts);
    let publications = coordinator.local_publications();
    assert_eq!(publications.len(), 1);
    let publication = &publications[0];
    assert_eq!(publication.metadata, Some(metadata));
    assert_eq!(
        publication.confidence,
        LocalPublicationConfidence::Unverified
    );
    assert_eq!(publication.manifest.job_id, id);
    assert_eq!(publication.manifest.files[0].path, job.files[0].folder);
    assert!(
        !serde_json::to_string(publication)
            .unwrap()
            .contains(src.path().to_str().unwrap())
    );
    assert_eq!(publication.nzb_xml, xml);

    // «Subir de nuevo desde cero»: a new id, so the checkpoints are not reused
    // and every article is posted again; the coordinator gets a new NZB.
    let fresh_id = uploads
        .start(ctx.clone(), uploads.fresh_job(&id).unwrap())
        .unwrap();
    assert_ne!(fresh_id, id);
    assert!(uploads.wait_idle(Duration::from_secs(30)).await);
    let fresh = &uploads.list()[0];
    assert_eq!(fresh.id, fresh_id);
    assert_eq!(fresh.state, LocalUploadState::Done);
    assert_eq!(fresh.coordinator, Some(LocalPublicationStatus::Submitted));
    assert_eq!(uploads.list().len(), 2, "the previous upload stays listed");
    assert!(e.nntp.article_count() > posts);
    let publications = coordinator.local_publications();
    assert_eq!(publications.len(), 2);
    assert_eq!(publications[1].manifest.job_id, fresh_id);
    assert_ne!(publications[1].nzb_xml, xml);
    let posts = e.nntp.article_count();

    // A copy in a different path cannot reuse the first job's checkpoints.
    // The sample check still finds the healthy copy, before posting to Usenet.
    let mut sample = reborn_core::SampleHasher::new(bytes.len() as u64);
    sample.update(0, &bytes);
    coordinator.seed_local_duplicate(bytes.len() as u64, sample.finalize_hex().unwrap());
    let mut copy = job;
    copy.files[0].path = src.path().join("copy.mkv");
    std::fs::write(&copy.files[0].path, bytes).unwrap();
    let copy_id = uploads.start(ctx.clone(), copy).unwrap();
    assert_ne!(copy_id, id);
    assert!(uploads.wait_idle(Duration::from_secs(30)).await);
    assert_eq!(uploads.list()[0].state, LocalUploadState::Duplicate);
    assert_eq!(e.nntp.article_count(), posts);
    assert_eq!(coordinator.local_publications().len(), 2);
    assert!(
        ctx.output_dir().read_dir().unwrap().all(|entry| entry
            .unwrap()
            .path()
            .extension()
            .unwrap()
            != "nzb")
    );

    // Asked explicitly, a fresh upload republishes even a known duplicate.
    let again = uploads
        .start(ctx.clone(), uploads.fresh_job(&copy_id).unwrap())
        .unwrap();
    assert!(uploads.wait_idle(Duration::from_secs(30)).await);
    let again = uploads.list().into_iter().find(|u| u.id == again).unwrap();
    assert_eq!(again.state, LocalUploadState::Done);
    assert!(e.nntp.article_count() > posts);
    assert_eq!(coordinator.local_publications().len(), 3);
}

/// «Subir» and «Colaborar» pause separately: the worker's manual pause does
/// not hold local uploads, and an upload's own pause holds only that upload.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn local_uploads_have_their_own_pause() {
    use reborn_worker::local_upload::{LocalFile, LocalJob, LocalUploadState, LocalUploads};
    let e = env(Default::default()).await;
    let src = tempfile::tempdir().unwrap();
    let file = |name: &str, seed: u64| {
        let path = src.path().join(name);
        std::fs::write(&path, synthetic::bytes(seed, 0, 1_000_000)).unwrap();
        LocalJob {
            title: name.into(),
            files: vec![LocalFile {
                path,
                name: format!("{name}.mkv"),
                folder: vec![],
                remote: None,
            }],
            account: None,
            metadata: None,
            fresh: None,
            remote: None,
        }
    };
    let ctx = Arc::new(e.ctx);
    let uploads = Arc::new(LocalUploads::default());

    // «Colaborar» paused: the local upload still runs to the end.
    ctx.scheduler.lock().await.set_manual_pause(true);
    assert_eq!(ctx.availability().await, Availability::Paused);
    let first = uploads.start(Arc::clone(&ctx), file("first", 11)).unwrap();
    assert!(uploads.wait_idle(Duration::from_secs(30)).await);
    let view = uploads.list().into_iter().find(|u| u.id == first).unwrap();
    assert_eq!(view.state, LocalUploadState::Done, "{:?}", view.error);
    // what was posted is counted for its account (per-account speed)
    let account = ctx.config.upload_profiles()[0].clone();
    let key = reborn_transfer::account_key(&account.host, account.username.as_deref());
    assert!(ctx.limits.uploaded_by(&key) >= 1_000_000);
    assert_eq!(ctx.limits.uploaded_by(&key), ctx.limits.upload.total());
    ctx.scheduler.lock().await.set_manual_pause(false);

    // Its own pause holds it (set while queued, before any article), and
    // resuming lets it finish.
    let slot = ctx.job_slots.acquire().await.unwrap();
    let second = uploads.start(Arc::clone(&ctx), file("second", 12)).unwrap();
    assert!(uploads.set_paused(&second, true));
    assert!(uploads.list().iter().any(|u| u.id == second && u.paused));
    drop(slot);
    tokio::time::sleep(Duration::from_millis(600)).await;
    let held = uploads.list().into_iter().find(|u| u.id == second).unwrap();
    assert_eq!(held.state, LocalUploadState::Running);
    assert!(held.progress.bytes_confirmed < 1_000_000);
    assert!(uploads.set_paused(&second, false));
    assert!(uploads.wait_idle(Duration::from_secs(30)).await);
    let view = uploads.list().into_iter().find(|u| u.id == second).unwrap();
    assert_eq!(view.state, LocalUploadState::Done, "{:?}", view.error);
    assert!(!view.paused);
    // a finished upload cannot be paused
    assert!(!uploads.set_paused(&second, true));
}

/// «Subir» from an AllDebrid magnet: the videos and subtitles are listed
/// (archives left out) and streamed to Usenet with the normalized names,
/// finding each file again even if the link lists them in another order.
#[tokio::test]
async fn remote_link_files_are_streamed_with_normalized_names() {
    use reborn_testkit::alldebrid_mock::MockMagnet;
    use reborn_worker::local_remote::RemoteOrigin;
    use reborn_worker::local_upload::{LocalFile, LocalJob};
    let e = env(Default::default()).await;
    for (name, size, seed) in [("a", 456_789u64, 5u64), ("b", 1_234, 6), ("c", 9_000, 7)] {
        let url = e.origin.add(name, FileSpec::new(size, seed));
        e.ad.add_link(
            &format!("https://ad.example/l/{name}"),
            MockLink {
                filename: name.into(),
                size,
                download_urls: vec![url],
                delayed_polls: 0,
                error: None,
            },
        );
    }
    let hash = "ab".repeat(20);
    let magnet = |files: serde_json::Value| MockMagnet {
        id: 42,
        hash: hash.clone(),
        name: "Movie.2020.1080p".into(),
        size: 467_023,
        status_code: 4,
        files,
    };
    let video = serde_json::json!({"n": "Movie.2020.1080p.mkv", "s": 456_789, "l": "https://ad.example/l/a"});
    let subs = serde_json::json!({"n": "Subs", "e": [{"n": "Movie.2020.es.srt", "s": 1_234, "l": "https://ad.example/l/b"}]});
    let rar =
        serde_json::json!({"n": "Extras.part01.rar", "s": 9_000, "l": "https://ad.example/l/c"});
    e.ad.add_magnet(magnet(serde_json::json!([
        {"n": "Movie.2020.1080p", "e": [video.clone(), subs.clone(), rar.clone()]}
    ])));
    let link = format!("magnet:?xt=urn:btih:{hash}");

    let listing = e.ctx.list_remote_link(&link).await.unwrap();
    assert_eq!(listing.archives, 1);
    let names: Vec<&str> = listing.files.iter().map(|f| f.file.name.as_str()).collect();
    assert_eq!(names, ["Movie.2020.1080p.mkv", "Movie.2020.es.srt"]);
    assert_eq!(listing.files[1].file.path, ["Movie.2020.1080p", "Subs"]);
    assert!(matches!(listing.origin, RemoteOrigin::AllDebrid { .. }));

    let job = LocalJob {
        title: "Movie (2020)".into(),
        files: vec![
            LocalFile {
                path: Default::default(),
                name: "Movie (2020) 1080p.mkv".into(),
                folder: vec![],
                remote: Some(listing.files[0].file.clone()),
            },
            LocalFile {
                path: Default::default(),
                name: "Movie (2020) 1080p.spa.srt".into(),
                folder: vec![],
                remote: Some(listing.files[1].file.clone()),
            },
        ],
        account: None,
        metadata: None,
        fresh: None,
        remote: Some(listing.origin.clone()),
    };

    // the link now lists its files in another order
    e.ad.add_magnet(magnet(serde_json::json!([
        {"n": "Movie.2020.1080p", "e": [rar, subs, video]}
    ])));
    let r = e
        .ctx
        .run_local(&job, &TransferControl::new(), None, 3)
        .await
        .unwrap();
    assert!(!r.nzb_xml.contains("Movie"));
    let manifest: reborn_transfer::naming::Manifest =
        serde_json::from_slice(&std::fs::read(&r.manifest_path).unwrap()).unwrap();
    assert_eq!(manifest.files[0].original_name, "Movie (2020) 1080p.mkv");
    assert_eq!(manifest.files[0].sha256, synthetic::sha256_hex(5, 456_789));
    assert_eq!(manifest.files[1].sha256, synthetic::sha256_hex(6, 1_234));

    // the same link again: same job, nothing posted twice
    let posts = e.nntp.article_count();
    let r2 = e
        .ctx
        .run_local(&job, &TransferControl::new(), None, 3)
        .await
        .unwrap();
    assert_eq!(r2.job_id, r.job_id);
    assert_eq!(e.nntp.article_count(), posts);

    // a file that is no longer in the link is not uploaded
    let mut gone = job.clone();
    let missing = gone.files[0].remote.as_mut().unwrap();
    missing.name = "Other.mkv".into();
    missing.source_file_id = Some("not-in-the-link".into());
    let err = e
        .ctx
        .run_local(&gone, &TransferControl::new(), None, 1)
        .await
        .unwrap_err();
    assert_eq!(err.to_string(), "remote_file_missing");
}

/// «Subir» from an NZB: its articles are downloaded from the Usenet account
/// and posted again with new names; nothing touches the disk.
#[tokio::test]
async fn nzb_contents_are_uploaded_again() {
    use reborn_worker::local_remote::RemoteOrigin;
    use reborn_worker::local_upload::{LocalFile, LocalJob};
    let e = env(Default::default()).await;
    // an NZB to start from: a local file uploaded with an obfuscated name
    let src = tempfile::tempdir().unwrap();
    let video = src.path().join("x.mkv");
    std::fs::write(&video, synthetic::bytes(9, 0, 333_333)).unwrap();
    let first = LocalJob {
        title: "first".into(),
        files: vec![LocalFile {
            path: video,
            name: "Some.Movie.2021.mkv".into(),
            folder: vec![],
            remote: None,
        }],
        account: None,
        metadata: None,
        fresh: None,
        remote: None,
    };
    let r = e
        .ctx
        .run_local(&first, &TransferControl::new(), None, 3)
        .await
        .unwrap();
    let nzb_path = src.path().join("release.nzb");
    std::fs::write(&nzb_path, &r.nzb_xml).unwrap();

    let listing = e.ctx.list_remote_nzb(&nzb_path).await.unwrap();
    // PAR2 volumes of the NZB are not listed
    assert_eq!(listing.files.len(), 1, "{:?}", listing.files);
    assert_eq!(listing.files[0].file.size, 333_333);
    assert!(listing.files[0].file.name.ends_with(".mkv"));
    let RemoteOrigin::Nzb { sha256, .. } = &listing.origin else {
        panic!("not an NZB origin");
    };
    assert_eq!(sha256.len(), 64);

    let job = LocalJob {
        title: "Some Movie (2021)".into(),
        files: vec![LocalFile {
            path: Default::default(),
            name: "Some Movie (2021).mkv".into(),
            folder: vec![],
            remote: Some(listing.files[0].file.clone()),
        }],
        account: None,
        metadata: None,
        fresh: None,
        remote: Some(listing.origin.clone()),
    };
    let posts = e.nntp.article_count();
    let again = e
        .ctx
        .run_local(&job, &TransferControl::new(), None, 3)
        .await
        .unwrap();
    assert!(e.nntp.article_count() > posts, "posted again");
    assert_ne!(again.job_id, r.job_id);
    let manifest: reborn_transfer::naming::Manifest =
        serde_json::from_slice(&std::fs::read(&again.manifest_path).unwrap()).unwrap();
    assert_eq!(manifest.files[0].original_name, "Some Movie (2021).mkv");
    assert_eq!(manifest.files[0].sha256, synthetic::sha256_hex(9, 333_333));

    // a changed NZB is not the job that was queued
    std::fs::write(&nzb_path, format!("{}\n", r.nzb_xml)).unwrap();
    assert_eq!(job.job_id().unwrap_err().to_string(), "nzb_changed");
}
