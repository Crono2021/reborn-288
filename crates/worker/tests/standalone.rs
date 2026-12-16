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
        ip_check_url: None,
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
                media_info: None,
            },
            LocalFile {
                path: subs.clone(),
                name: "Dark (2017) - S02E08 - Fin y principio.spa.srt".into(),
                folder: folder.clone(),
                remote: None,
                media_info: None,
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
            media_info: None,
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
        audio_languages: vec!["spa".into(), "eng".into()],
        quality: Some("1080p".into()),
    };
    let job = LocalJob {
        title: "Dark (2017) - S02E08".into(),
        files: vec![LocalFile {
            path,
            name: "Dark - S02E08.mkv".into(),
            folder: vec!["Dark (2017)".into(), "Temporada 2".into()],
            remote: None,
            media_info: Some(reborn_protocol::FileMediaInfo {
                width: 3840,
                height: 2160,
                video_codec: "h265".into(),
                hdr_format: "HDR10+".into(),
                audio: vec![],
                subtitles: vec![],
                duration_secs: Some(60),
                container_title: String::new(),
                container_ext: "mkv".into(),
            }),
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
    // the MediaInfo analysis made before the upload is what is reported
    assert_eq!(
        publication.manifest.files[0]
            .media_info
            .as_ref()
            .map(|m| m.hdr_format.as_str()),
        Some("HDR10+")
    );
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
                media_info: None,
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

    let listing = e.ctx.list_remote_link(&link, None).await.unwrap();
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
                media_info: None,
            },
            LocalFile {
                path: Default::default(),
                name: "Movie (2020) 1080p.spa.srt".into(),
                folder: vec![],
                remote: Some(listing.files[1].file.clone()),
                media_info: None,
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

/// Separate hoster links can supply the volumes of one RAR set.
#[tokio::test]
async fn remote_hoster_links_are_uploaded_as_one_rar_set() {
    use reborn_rar::writer::{Entry, rar5};
    use reborn_worker::local_upload::{LocalFile, LocalJob};

    let e = env(Default::default()).await;
    let video = synthetic::bytes(17, 0, 470_003);
    let volumes = rar5(
        &[Entry {
            name: "Travel.2005.mkv",
            data: &video,
        }],
        160_000,
        None,
        0,
    );
    assert_eq!(volumes.len(), 3);
    let links: Vec<_> = volumes
        .into_iter()
        .enumerate()
        .map(|(i, data)| {
            let size = data.len() as u64;
            let url = e
                .origin
                .add(&format!("part{i}"), FileSpec::from_bytes(data));
            let link = format!("https://hoster.example/?volume-{i}");
            e.ad.add_link(
                &link,
                MockLink {
                    filename: format!("Travel.Part{}.rar", i + 1),
                    size,
                    download_urls: vec![url],
                    delayed_polls: 0,
                    error: None,
                },
            );
            link
        })
        .collect();

    // Both a missing last volume (found in the RAR) and a gap in the names
    // should be reported as missing volumes.
    for input in [links[0].clone(), format!("{}\n{}", links[0], links[2])] {
        let listing = e.ctx.list_remote_link(&input, None).await.unwrap();
        assert!(listing.files.is_empty());
        assert_eq!((listing.archives, listing.locked), (0, 0));
        assert_eq!(listing.incomplete.len(), 1);
        assert!(listing.incomplete[0].starts_with("Travel"));
    }

    let pasted = format!("{}\r\n{}\n{}  {}", links[2], links[0], links[1], links[0]);
    let listing = e.ctx.list_remote_link(&pasted, None).await.unwrap();
    assert!(listing.incomplete.is_empty());
    assert_eq!((listing.archives, listing.locked), (0, 0));
    assert_eq!(listing.files.len(), 1);
    let file = &listing.files[0].file;
    assert_eq!(file.name, "Travel.2005.mkv");
    assert_eq!(file.size, video.len() as u64);
    assert_eq!(file.archive.as_ref().unwrap().volumes.len(), links.len());
    assert_eq!(
        e.ctx
            .list_remote_link(&links.join("\n"), None)
            .await
            .unwrap()
            .origin
            .key(),
        listing.origin.key()
    );

    let job = LocalJob {
        title: "Travel".into(),
        files: vec![LocalFile {
            path: Default::default(),
            name: file.name.clone(),
            folder: vec![],
            remote: Some(file.clone()),
            media_info: None,
        }],
        account: None,
        metadata: None,
        fresh: None,
        remote: Some(listing.origin),
    };
    // Upload uses the persisted origin and its own resolution of the links.
    let job = serde_json::from_slice(&serde_json::to_vec(&job).unwrap()).unwrap();
    let done = e
        .ctx
        .run_local(&job, &TransferControl::new(), None, 3)
        .await
        .unwrap();
    let manifest: reborn_transfer::naming::Manifest =
        serde_json::from_slice(&std::fs::read(&done.manifest_path).unwrap()).unwrap();
    assert_eq!(manifest.files[0].sha256, synthetic::sha256_hex(17, 470_003));
}

#[tokio::test]
async fn remote_direct_file_is_uploaded_without_alldebrid_or_ranges() {
    use reborn_worker::local_upload::{LocalFile, LocalJob};

    let e = env(Default::default()).await;
    e.ctx.secrets.delete(names::ALLDEBRID_API_KEY).unwrap();
    let name = "Travel (2005).mkv";
    let size = 340_003;
    let mut spec = FileSpec::new(size, 23);
    spec.range_support = false;
    spec.content_disposition = Some(format!("attachment; filename=\"{name}\""));
    let url = e.origin.add("download", spec);
    let link = format!("{url}?token=mock-signed-download");
    let listing = e.ctx.list_remote_direct(&link, None).await.unwrap();
    assert_eq!(listing.origin.kind(), "direct");
    assert_eq!(listing.files.len(), 1);
    let file = &listing.files[0].file;
    assert_eq!(file.name, name);
    assert_eq!(file.size, size);

    let job = LocalJob {
        title: "Travel".into(),
        files: vec![LocalFile {
            path: Default::default(),
            name: name.into(),
            folder: vec![],
            remote: Some(file.clone()),
            media_info: None,
        }],
        account: None,
        metadata: None,
        fresh: None,
        remote: Some(listing.origin),
    };
    let job_json = serde_json::to_string(&job).unwrap();
    assert!(!job_json.contains(&url));
    assert!(!job_json.contains("mock-signed-download"));
    let job = serde_json::from_str(&job_json).unwrap();
    let done = e
        .ctx
        .run_local(&job, &TransferControl::new(), None, 3)
        .await
        .unwrap();
    let manifest: reborn_transfer::naming::Manifest =
        serde_json::from_slice(&std::fs::read(&done.manifest_path).unwrap()).unwrap();
    let expected = synthetic::sha256_hex(23, size);
    assert_eq!(manifest.files[0].sha256, expected);
    let nzb = Nzb::parse(done.nzb_xml.as_bytes()).unwrap();
    let nntp = e.ctx.nntp_config(e.ctx.profile().unwrap()).unwrap();
    let downloaded = reborn_transfer::verify::download_file(&nntp, &nzb.files[0], None)
        .await
        .unwrap();
    assert_eq!(downloaded.sha256, expected);
    assert_eq!(e.ad.unlock_count(&link), 0);
}

#[tokio::test]
async fn remote_direct_rejects_html_and_respects_the_network_policy() {
    let mut e = env(Default::default()).await;
    let mut spec = FileSpec::from_bytes(b"<html>file landing page</html>".as_slice());
    spec.content_type = "text/html";
    let url = e.origin.add("page", spec);
    let result = e.ctx.list_remote_direct(&url, None).await.unwrap_err();
    assert_eq!(result.to_string(), "direct_link_not_file");

    e.ctx.overrides.policy = NetPolicy::STRICT;
    let result = e
        .ctx
        .list_remote_direct("https://127.0.0.1/download.mkv", None)
        .await
        .unwrap_err();
    assert_eq!(result.to_string(), "direct_link_invalid");
    assert_eq!(e.nntp.article_count(), 0);
}

#[tokio::test]
async fn remote_direct_rar_volumes_are_streamed_as_one_file() {
    use reborn_rar::writer::{Entry, rar5};
    use reborn_worker::local_upload::{LocalFile, LocalJob};

    let e = env(Default::default()).await;
    e.ctx.secrets.delete(names::ALLDEBRID_API_KEY).unwrap();
    let size = 310_003;
    let video = synthetic::bytes(24, 0, size);
    let links: Vec<_> = rar5(
        &[Entry {
            name: "Travel (2005).mkv",
            data: &video,
        }],
        160_000,
        None,
        0,
    )
    .into_iter()
    .enumerate()
    .map(|(i, data)| {
        let name = format!("Travel.part{}.rar", i + 1);
        e.origin.add(&name, FileSpec::from_bytes(data))
    })
    .collect();

    let first = e.ctx.list_remote_direct(&links[0], None).await.unwrap();
    assert_eq!(first.incomplete, ["Travel.part1.rar"]);
    assert!(first.files.is_empty());

    e.origin
        .update("Travel.part1.rar", |spec| spec.range_support = false);
    let result = e.ctx.list_remote_direct(&links[0], None).await.unwrap_err();
    assert_eq!(result.to_string(), "direct_ranges_required");
    e.origin
        .update("Travel.part1.rar", |spec| spec.range_support = true);

    let listing = e
        .ctx
        .list_remote_direct(&links.join("\n"), None)
        .await
        .unwrap();
    assert!(listing.incomplete.is_empty());
    assert_eq!(listing.files.len(), 1);
    let file = &listing.files[0].file;
    assert_eq!(file.archive.as_ref().unwrap().volumes.len(), links.len());
    let job = LocalJob {
        title: "Travel".into(),
        files: vec![LocalFile {
            path: Default::default(),
            name: file.name.clone(),
            folder: vec![],
            remote: Some(file.clone()),
            media_info: None,
        }],
        account: None,
        metadata: None,
        fresh: None,
        remote: Some(listing.origin),
    };
    let done = e
        .ctx
        .run_local(&job, &TransferControl::new(), None, 3)
        .await
        .unwrap();
    let manifest: reborn_transfer::naming::Manifest =
        serde_json::from_slice(&std::fs::read(&done.manifest_path).unwrap()).unwrap();
    assert_eq!(
        manifest.files[0].sha256,
        synthetic::sha256_hex(24, size as u64)
    );
}

#[tokio::test]
async fn remote_direct_without_ranges_downloads_only_after_consent() {
    use reborn_rar::writer::{Entry, rar5};
    use reborn_worker::local_upload::{LocalFile, LocalJob};

    let e = env(Default::default()).await;
    e.ctx.secrets.delete(names::ALLDEBRID_API_KEY).unwrap();
    let video_size = 280_003;
    let video = synthetic::bytes(25, 0, video_size);
    let password = "test-archive-password";
    let volumes = rar5(
        &[Entry {
            name: "Travel (2005).mkv",
            data: &video,
        }],
        150_000,
        Some(password),
        4,
    );
    assert_eq!(volumes.len(), 2);
    let mut links = Vec::new();
    for (i, data) in volumes.iter().enumerate() {
        let name = format!("Travel.part{}.rar", i + 1);
        let mut spec = FileSpec::from_bytes(data.clone());
        spec.range_support = i > 0;
        spec.reject_ranges = i == 0;
        links.push(e.origin.add(&name, spec));
    }
    let input = links.join("\n");

    let mut unsupported = FileSpec::from_bytes(b"unsupported archive".as_slice());
    unsupported.range_support = false;
    let unsupported = e.origin.add("Unsupported.7z", unsupported);
    let listing = e.ctx.list_remote_direct(&unsupported, None).await.unwrap();
    assert_eq!(listing.archives, 1);
    assert!(listing.files.is_empty());

    let error = e.ctx.list_remote_direct(&input, None).await.unwrap_err();
    assert_eq!(error.to_string(), "direct_ranges_required");
    let cache = e.ctx.paths.data_dir.join("direct-downloads");
    assert!(!cache.exists());
    assert_eq!(e.nntp.article_count(), 0);

    let (listings, downloaded_path) = e
        .ctx
        .list_remote_direct_with_fallback(&input, None, true)
        .await
        .unwrap();
    let path = downloaded_path.expect("approved download folder");
    assert!(path.starts_with(&cache));
    assert_eq!(
        listings.iter().map(|listing| listing.locked).sum::<usize>(),
        1
    );
    assert!(listings.iter().all(|listing| listing.files.is_empty()));
    assert_eq!(e.nntp.article_count(), 0, "adding links must not publish");
    for (i, data) in volumes.iter().enumerate() {
        assert_eq!(
            &std::fs::read(path.join(format!("Travel.part{}.rar", i + 1))).unwrap(),
            data
        );
    }

    // The password retry opens the saved volumes, even if the URLs expire.
    e.origin.state.files.lock().unwrap().clear();
    let listings = e
        .ctx
        .list_disk_archives(std::slice::from_ref(&path), Some(password))
        .await
        .unwrap();
    assert_eq!(listings.len(), 1);
    let listing = &listings[0];
    assert_eq!(listing.files.len(), 1);
    let file = &listing.files[0].file;
    let job = LocalJob {
        title: "Travel".into(),
        files: vec![LocalFile {
            path: Default::default(),
            name: file.name.clone(),
            folder: vec![],
            remote: Some(file.clone()),
            media_info: None,
        }],
        account: None,
        metadata: None,
        fresh: None,
        remote: Some(listing.origin.clone()),
    };
    let done = e
        .ctx
        .run_local(&job, &TransferControl::new(), None, 3)
        .await
        .unwrap();
    let nzb = Nzb::parse(done.nzb_xml.as_bytes()).unwrap();
    let nntp = e.ctx.nntp_config(e.ctx.profile().unwrap()).unwrap();
    let downloaded = reborn_transfer::verify::download_file(&nntp, &nzb.files[0], None)
        .await
        .unwrap();
    assert_eq!(
        downloaded.sha256,
        synthetic::sha256_hex(25, video_size as u64)
    );
}

#[tokio::test]
async fn remote_direct_zip_streams_or_saves_after_consent() {
    use reborn_worker::local_remote::{ArchiveKind, RemoteOrigin};
    use reborn_worker::local_upload::{LocalFile, LocalJob};
    use std::io::{Cursor, Write};
    use zip::CompressionMethod;
    use zip::write::SimpleFileOptions;

    let e = env(Default::default()).await;
    e.ctx.secrets.delete(names::ALLDEBRID_API_KEY).unwrap();
    let size = 280_003;
    let file_name = "Travel (2005).mkv";
    let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
    zip.start_file(
        format!("Travel/{file_name}"),
        SimpleFileOptions::default()
            .compression_method(CompressionMethod::Stored)
            .large_file(true),
    )
    .unwrap();
    zip.write_all(&synthetic::bytes(27, 0, size)).unwrap();
    zip.start_file(
        "Travel/Compressed.mkv",
        SimpleFileOptions::default().compression_method(CompressionMethod::Deflated),
    )
    .unwrap();
    zip.write_all(b"compressed member").unwrap();
    let archive = zip.finish().unwrap().into_inner();
    let mut spec = FileSpec::from_bytes(archive.clone());
    spec.content_disposition = Some("attachment; filename=Travel.zip".into());
    spec.content_type = "application/zip";
    let link = e.origin.add("archive", spec);

    let ranged = e.ctx.list_remote_direct(&link, None).await.unwrap();
    assert!(matches!(ranged.origin, RemoteOrigin::Direct { .. }));
    assert_eq!(ranged.files.len(), 1);
    assert_eq!(ranged.archives, 1, "the deflated member was skipped");
    let cache = e.ctx.paths.data_dir.join("direct-downloads");
    assert!(!cache.exists());

    // This origin advertises ranges but sends 200 with the whole archive.
    e.origin.update("archive", |spec| {
        spec.range_support = false;
        spec.advertise_ranges = true;
    });
    let error = e.ctx.list_remote_direct(&link, None).await.unwrap_err();
    assert_eq!(error.to_string(), "direct_ranges_required");
    assert!(!cache.exists());
    assert_eq!(e.nntp.article_count(), 0);

    let (listings, path) = e
        .ctx
        .list_remote_direct_with_fallback(&link, None, true)
        .await
        .unwrap();
    let path = path.expect("downloaded ZIP folder");
    assert_eq!(std::fs::read(path.join("Travel.zip")).unwrap(), archive);
    assert_eq!(std::fs::read_dir(&path).unwrap().count(), 1);
    let saved = listings
        .into_iter()
        .find(|listing| listing.origin == RemoteOrigin::Disk { root: path.clone() })
        .unwrap();
    assert_eq!(saved.archives, 1);
    assert_eq!(saved.files.len(), 1);
    assert_eq!(
        e.nntp.article_count(),
        0,
        "preparing links does not publish"
    );

    for (listing, title) in [(ranged, "Ranged ZIP"), (saved, "Saved ZIP")] {
        let file = &listing.files[0].file;
        assert_eq!(file.archive_kind(), Some(ArchiveKind::Zip));
        assert_eq!(file.name, file_name);
        assert_eq!(file.size, size as u64);
        if matches!(listing.origin, RemoteOrigin::Direct { .. }) {
            e.origin.update("archive", |spec| spec.range_support = true);
        } else {
            // The on-disk ZIP must be usable when the URL is gone.
            e.origin.state.files.lock().unwrap().clear();
        }
        let job = LocalJob {
            title: title.into(),
            files: vec![LocalFile {
                path: Default::default(),
                name: file_name.into(),
                folder: vec![],
                remote: Some(file.clone()),
                media_info: None,
            }],
            account: None,
            metadata: None,
            fresh: None,
            remote: Some(listing.origin),
        };
        let job = serde_json::from_slice(&serde_json::to_vec(&job).unwrap()).unwrap();
        let result = e
            .ctx
            .run_local(&job, &TransferControl::new(), None, 3)
            .await
            .unwrap();
        let nzb = Nzb::parse(result.nzb_xml.as_bytes()).unwrap();
        let nntp = e.ctx.nntp_config(e.ctx.profile().unwrap()).unwrap();
        let uploaded = reborn_transfer::verify::download_file(&nntp, &nzb.files[0], None)
            .await
            .unwrap();
        assert_eq!(uploaded.sha256, synthetic::sha256_hex(27, size as u64));
    }
}

#[tokio::test]
async fn remote_direct_download_reports_progress_and_cleans_up_on_cancel() {
    use reborn_worker::local_remote::DirectDownloadControl;
    use tokio_util::sync::CancellationToken;

    let e = env(Default::default()).await;
    let total = 3_000_000;
    let mut spec = FileSpec::new(total, 29);
    spec.range_support = false;
    spec.throttle_bps = 320_000;
    let link = e.origin.add("Travel.zip", spec);
    let token = CancellationToken::new();
    let reports = Arc::new(std::sync::Mutex::new(Vec::new()));
    let control = DirectDownloadControl::new(token.clone(), {
        let reports = Arc::clone(&reports);
        move |progress| {
            reports.lock().unwrap().push(progress);
            if progress.downloaded_bytes > 0 {
                token.cancel();
            }
        }
    });
    let result = tokio::time::timeout(
        Duration::from_secs(8),
        e.ctx
            .list_remote_direct_controlled(&link, None, true, &control),
    )
    .await
    .unwrap()
    .unwrap_err();
    assert_eq!(result.to_string(), "download_cancelled");
    let reports = reports.lock().unwrap();
    assert_eq!(reports[0].downloaded_bytes, 0);
    let progress = reports.last().unwrap();
    assert_eq!(progress.total_bytes, total);
    assert!((1..total).contains(&progress.downloaded_bytes));
    assert!(progress.bytes_per_second > 0);
    let cache = e.ctx.paths.data_dir.join("direct-downloads");
    assert!(std::fs::read_dir(cache).unwrap().next().is_none());
    assert_eq!(e.nntp.article_count(), 0);
}

#[tokio::test]
async fn remote_direct_full_download_cleans_up_an_interrupted_archive() {
    let e = env(Default::default()).await;
    let mut spec = FileSpec::new(300_000, 28);
    spec.range_support = false;
    spec.throttle_bps = 2_000_000;
    spec.fail_after_bytes = Some(64 * 1024);
    spec.failures_remaining = 100;
    let link = e.origin.add("Travel.part1.rar", spec);

    assert!(
        e.ctx
            .list_remote_direct_with_fallback(&link, None, true)
            .await
            .is_err()
    );
    let cache = e.ctx.paths.data_dir.join("direct-downloads");
    assert!(std::fs::read_dir(cache).unwrap().next().is_none());
    assert_eq!(e.nntp.article_count(), 0);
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
            media_info: None,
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
            media_info: None,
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

/// An NZB of an encrypted RAR 5 set (headers too, like the posts with a
/// password in the NZB): its video is listed with its real name, read from
/// the volumes and re-uploaded as one file.
#[tokio::test]
async fn encrypted_rar_volumes_in_an_nzb_are_uploaded_as_one_file() {
    use reborn_rar::writer::{Entry, rar5};
    use reborn_worker::local_upload::{LocalFile, LocalJob};
    let e = env(Default::default()).await;
    let video = synthetic::bytes(11, 0, 200_003);
    let subs = b"1\n00:00:01,000 --> 00:00:02,000\nHola\n".to_vec();
    let volumes = rar5(
        &[
            Entry {
                name: "Tierra S02/Tierra.S02E01.mkv",
                data: &video,
            },
            Entry {
                name: "Tierra S02/Tierra.S02E01.es.srt",
                data: &subs,
            },
        ],
        70_000,
        Some("pjdo-test"),
        4,
    );
    assert!(volumes.len() >= 3);
    // post each volume, then build the NZB a poster would share: volume
    // names in the subjects and the password in the head
    let src = tempfile::tempdir().unwrap();
    let mut nzb = reborn_nzb::Nzb {
        meta: vec![("password".into(), "pjdo-test".into())],
        files: Vec::new(),
    };
    for (i, v) in volumes.iter().enumerate() {
        let path = src.path().join(format!("v{i}"));
        std::fs::write(&path, v).unwrap();
        let job = LocalJob {
            title: format!("v{i}"),
            files: vec![LocalFile {
                path,
                name: format!("v{i}.bin"),
                folder: vec![],
                remote: None,
                media_info: None,
            }],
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
        let posted = reborn_nzb::Nzb::parse(r.nzb_xml.as_bytes()).unwrap();
        let mut file = posted
            .files
            .into_iter()
            .find(|f| !reborn_nzb::published_file_name(&f.subject).ends_with(".par2"))
            .unwrap();
        file.subject = format!(
            "[{}/{}] - \"Pxz57.part{}.rar\" yEnc (1/{}) {}",
            i + 1,
            volumes.len(),
            i + 1,
            file.segments.len(),
            v.len()
        );
        nzb.files.push(file);
    }
    let nzb_path = src.path().join("Tierra.nzb");
    std::fs::write(&nzb_path, nzb.to_xml().unwrap()).unwrap();

    let listing = e.ctx.list_remote_nzb(&nzb_path).await.unwrap();
    assert_eq!((listing.archives, listing.locked), (0, 0));
    let names: Vec<&str> = listing.files.iter().map(|f| f.file.name.as_str()).collect();
    assert_eq!(names, ["Tierra.S02E01.mkv", "Tierra.S02E01.es.srt"]);
    let mkv = &listing.files[0].file;
    assert_eq!(mkv.size, video.len() as u64);
    assert_eq!(mkv.path, ["Tierra S02"]);
    assert_eq!(mkv.archive.as_ref().unwrap().volumes.len(), volumes.len());

    let job = LocalJob {
        title: "Tierra".into(),
        files: listing
            .files
            .iter()
            .map(|f| LocalFile {
                path: Default::default(),
                name: f.file.name.clone(),
                folder: vec![],
                remote: Some(f.file.clone()),
                media_info: None,
            })
            .collect(),
        account: None,
        metadata: None,
        fresh: None,
        remote: Some(listing.origin.clone()),
    };
    let done = e
        .ctx
        .run_local(&job, &TransferControl::new(), None, 3)
        .await
        .unwrap();
    let manifest: reborn_transfer::naming::Manifest =
        serde_json::from_slice(&std::fs::read(&done.manifest_path).unwrap()).unwrap();
    assert_eq!(manifest.files[0].sha256, synthetic::sha256_hex(11, 200_003));
    assert_eq!(manifest.files[1].size, subs.len() as u64);

    // without the password in the NZB the set is only counted as locked
    let mut plain = nzb.clone();
    plain.meta.clear();
    std::fs::write(&nzb_path, plain.to_xml().unwrap()).unwrap();
    let listing = e.ctx.list_remote_nzb(&nzb_path).await.unwrap();
    assert_eq!((listing.files.len(), listing.locked), (0, 1));
}

/// Archives on this computer: RAR 4 volumes and a plain `.001` split are
/// listed from their folder and uploaded as single files.
#[tokio::test]
async fn archives_on_disk_are_uploaded_as_single_files() {
    use reborn_rar::writer::{Entry, rar4};
    use reborn_worker::local_remote::{ArchiveKind, RemoteOrigin};
    use reborn_worker::local_upload::{LocalFile, LocalJob};
    let e = env(Default::default()).await;
    let dir = tempfile::tempdir().unwrap();
    let movie = synthetic::bytes(12, 0, 90_000);
    let disc = vec![0u8; 4_000];
    for (i, v) in rar4(
        &[
            Entry {
                name: "Old.Movie.1999.avi",
                data: &movie,
            },
            // not playable: left out and named in the listing
            Entry {
                name: "Old.Movie.1999.iso",
                data: &disc,
            },
            // the usual extras are left out without a word
            Entry {
                name: "Old.Movie.1999.nfo",
                data: b"release notes",
            },
        ],
        40_000,
    )
    .iter()
    .enumerate()
    {
        let name = if i == 0 {
            "old.rar".to_string()
        } else {
            format!("old.r{:02}", i - 1)
        };
        std::fs::write(dir.path().join(name), v).unwrap();
    }
    let show = synthetic::bytes(13, 0, 50_000);
    let split = dir.path().join("Split");
    std::fs::create_dir(&split).unwrap();
    for (i, c) in show.chunks(20_000).enumerate() {
        std::fs::write(split.join(format!("Show.S01E01.mkv.{:03}", i + 1)), c).unwrap();
    }
    std::fs::write(dir.path().join("notes.7z"), b"7z").unwrap();

    let listings = e
        .ctx
        .list_disk_archives(&[dir.path().to_path_buf()], None)
        .await
        .unwrap();
    assert_eq!(listings.len(), 1);
    let listing = &listings[0];
    assert_eq!(
        listing.origin,
        RemoteOrigin::Disk {
            root: dir.path().to_path_buf()
        }
    );
    assert_eq!(listing.archives, 1, "the .7z");
    assert_eq!(listing.skipped, ["Old.Movie.1999.iso"]);
    let mut files: Vec<_> = listing.files.iter().map(|f| f.file.clone()).collect();
    files.sort_by(|a, b| a.name.cmp(&b.name));
    assert_eq!(files[0].name, "Old.Movie.1999.avi");
    assert_eq!(files[0].archive_kind(), Some(ArchiveKind::Rar));
    assert_eq!(files[1].name, "Show.S01E01.mkv");
    assert_eq!(files[1].archive_kind(), Some(ArchiveKind::Split));
    assert_eq!(files[1].path, ["Split"]);

    for (f, seed, size) in [(&files[0], 12, 90_000u64), (&files[1], 13, 50_000)] {
        let job = LocalJob {
            title: f.name.clone(),
            files: vec![LocalFile {
                path: Default::default(),
                name: f.name.clone(),
                folder: vec![],
                remote: Some(f.clone()),
                media_info: None,
            }],
            account: None,
            metadata: None,
            fresh: None,
            remote: Some(listing.origin.clone()),
        };
        let done = e
            .ctx
            .run_local(&job, &TransferControl::new(), None, 3)
            .await
            .unwrap();
        let manifest: reborn_transfer::naming::Manifest =
            serde_json::from_slice(&std::fs::read(&done.manifest_path).unwrap()).unwrap();
        assert_eq!(manifest.files[0].sha256, synthetic::sha256_hex(seed, size));
    }

    // a volume that changed size is no longer the job that was listed
    std::fs::write(split.join("Show.S01E01.mkv.002"), b"short").unwrap();
    let job = LocalJob {
        title: "x".into(),
        files: vec![LocalFile {
            path: Default::default(),
            name: "x.mkv".into(),
            folder: vec![],
            remote: Some(files[1].clone()),
            media_info: None,
        }],
        account: None,
        metadata: None,
        fresh: None,
        remote: Some(listing.origin.clone()),
    };
    let err = e
        .ctx
        .run_local(&job, &TransferControl::new(), None, 1)
        .await
        .unwrap_err();
    assert_eq!(err.to_string(), "remote_file_missing");
}
