//! The renamer against `reborn_testkit::metadata_mock` (local TMDB v3 and
//! TheTVDB v4 doubles): request shapes, scoring, paging, retries, token
//! renewal, episode lists and the whole scan → identify → rename flow.
//! Nothing here reaches the real services.

use super::providers::{
    Client, Endpoints, Keys, MediaKind, Provider, ProviderError, auto_pick_movie, auto_pick_tv,
};
use super::session::{ScanMode, Session, Status};
use reborn_core::Secret;
use reborn_providers::net_guard::NetPolicy;
use reborn_testkit::metadata_mock::{MOCK_TMDB_KEY, MOCK_TVDB_KEY, MetadataMock};
use std::sync::atomic::Ordering;
use std::time::Duration;

fn client(m: &MetadataMock, tmdb: Option<&str>, tvdb: Option<&str>) -> Client {
    let ep = Endpoints {
        tmdb: m.tmdb_base(),
        tvdb: m.tvdb_base(),
        policy: NetPolicy::LOCAL_TESTING,
        min_interval: Duration::ZERO,
    };
    Client::new(
        ep,
        Keys {
            tmdb: tmdb.map(Secret::new),
            tvdb: tvdb.map(Secret::new),
            tvdb_pin: None,
        },
    )
    .expect("client")
}

#[tokio::test]
async fn tmdb_movie_search_scores_and_pages() {
    let m = MetadataMock::start().await;
    let c = client(&m, Some(MOCK_TMDB_KEY), None);
    let list = c.search_movie("Dune", 2021, "", "").await.expect("search");
    assert_eq!(
        list.iter().map(|c| c.id.as_str()).collect::<Vec<_>>(),
        vec!["438631", "841"]
    );
    assert_eq!(list[0].score, 1.0);
    assert!(list[1].score < 1.0);
    assert_eq!(auto_pick_movie(&list), Some(0));
    // Spanish results, and the key never appears in what the server logged
    let reqs = m.requests();
    assert!(reqs.iter().all(|r| !r.contains(MOCK_TMDB_KEY)));
    assert!(reqs.iter().any(|r| r.starts_with("/3/search/movie?")
        && r.contains("language=es-ES")
        && r.contains("query=Dune")));

    // the original title counts too: "Alien" is 100% for the 1979 film
    let list = c.search_movie("Alien", 0, "", "").await.expect("search");
    assert_eq!(
        list.iter().map(|c| c.id.as_str()).collect::<Vec<_>>(),
        vec!["348", "8077"]
    );
    assert_eq!(auto_pick_movie(&list), Some(0));

    // without a year both "Dune" films are 100%: tmm refuses to guess
    let list = c.search_movie("Dune", 0, "", "").await.expect("search");
    assert_eq!((list[0].year, list[1].year), (1984, 2021));
    assert_eq!(auto_pick_movie(&list), None);

    // results spread over pages (two per page here) are all read
    let list = c.search_movie("Alien", 1979, "", "").await.expect("search");
    assert_eq!(list.len(), 2);
    let all = m.requests();
    assert!(all.iter().any(|r| r.starts_with("/3/search/movie?")
        && r.contains("page=1")
        && r.contains("query=Alien")));
}

#[tokio::test]
async fn tmdb_by_imdb_id_and_by_tmdb_id() {
    let m = MetadataMock::start().await;
    let c = client(&m, Some(MOCK_TMDB_KEY), None);
    let list = c
        .search_movie("Alien", 1979, "tt0078748", "")
        .await
        .expect("find");
    assert_eq!(
        (list.len(), list[0].id.as_str(), list[0].score),
        (1, "348", 1.0)
    );
    assert!(
        m.requests()
            .iter()
            .any(|r| r.starts_with("/3/find/tt0078748?") && r.contains("external_source=imdb_id"))
    );

    let list = c
        .search_movie("whatever", 0, "", "841")
        .await
        .expect("by id");
    assert_eq!(
        (list[0].id.as_str(), list[0].year, list[0].score),
        ("841", 1984, 1.0)
    );
}

#[tokio::test]
async fn key_errors_and_retries() {
    let m = MetadataMock::start().await;
    let missing = client(&m, None, None);
    assert_eq!(
        missing.search_movie("Dune", 0, "", "").await.unwrap_err(),
        ProviderError::MissingKey(Provider::Tmdb)
    );
    let wrong = client(&m, Some("ffffffffffffffffffffffffffffffff"), None);
    assert_eq!(
        wrong.search_movie("Dune", 0, "", "").await.unwrap_err(),
        ProviderError::InvalidKey(Provider::Tmdb)
    );
    let bad_tvdb = client(&m, None, Some("nope"));
    assert_eq!(
        bad_tvdb.search_tv("Breaking Bad", 0, "").await.unwrap_err(),
        ProviderError::InvalidKey(Provider::Tvdb)
    );

    // 429 twice, then success (Retry-After: 0)
    m.state.force_429.store(2, Ordering::SeqCst);
    let ok = client(&m, Some(MOCK_TMDB_KEY), None);
    assert_eq!(
        ok.search_movie("Dune", 2021, "", "")
            .await
            .expect("retried")[0]
            .id,
        "438631"
    );
    // a third 429 in a row is given up on
    m.state.force_429.store(3, Ordering::SeqCst);
    let fresh = client(&m, Some(MOCK_TMDB_KEY), None);
    assert!(matches!(
        fresh.search_movie("Heat", 0, "", "").await,
        Err(ProviderError::Rejected(_))
    ));
}

#[tokio::test]
async fn tvdb_search_episodes_and_token_renewal() {
    let m = MetadataMock::start().await;
    let c = client(&m, None, Some(MOCK_TVDB_KEY));
    let list = c.search_tv("Breaking Bad", 0, "").await.expect("search");
    assert_eq!(list.len(), 1);
    assert_eq!(
        (list[0].provider, list[0].id.as_str(), list[0].year),
        (Provider::Tvdb, "81189", 2008)
    );
    assert_eq!(auto_pick_tv(&list), Some(0));
    assert!(
        m.requests()
            .iter()
            .any(|r| r == "/v4/search?query=Breaking Bad&type=series")
    );

    // "(year)" is removed from titles; Spanish translation first
    let list = c.search_tv("Metástasis", 0, "").await.expect("search");
    assert_eq!((list[0].title.as_str(), list[0].year), ("Metástasis", 2014));
    let got = c
        .search_tv("Game of Thrones", 2011, "")
        .await
        .expect("search");
    assert_eq!(got[0].title, "Juego de tronos");

    // by IMDb id through /search/remoteid
    let list = c.search_tv("x", 0, "tt0903747").await.expect("remoteid");
    assert_eq!((list[0].id.as_str(), list[0].score), ("81189", 1.0));

    // the token expires: one new login, then the call goes through
    m.state.expire_tvdb_token.store(1, Ordering::SeqCst);
    let before = m.state.logins.load(Ordering::SeqCst);
    let eps = c.episodes(&list[0], &[1]).await.expect("episodes");
    assert_eq!(m.state.logins.load(Ordering::SeqCst), before + 1);
    // Spanish first, English fills the gap, both pages read
    assert_eq!(eps.titles.get(&(1, 1)).map(String::as_str), Some("Piloto"));
    assert_eq!(
        eps.titles.get(&(1, 3)).map(String::as_str),
        Some("...And the Bag's in the River")
    );
    assert_eq!(
        eps.titles.get(&(0, 1)).map(String::as_str),
        Some("Especial")
    );
    assert_eq!(eps.aired.get("2008-01-27"), Some(&(1, 2)));
    assert!(
        m.requests()
            .iter()
            .any(|r| r == "/v4/series/81189/episodes/default/spa?page=1")
    );

    let by_id = c.tvdb_by_id("121361").await.expect("by id");
    assert_eq!(
        (by_id.title.as_str(), by_id.year),
        ("Juego de tronos", 2011)
    );
}

#[tokio::test]
async fn tmdb_tv_fallback_without_tvdb_key() {
    let m = MetadataMock::start().await;
    let c = client(&m, Some(MOCK_TMDB_KEY), None);
    let mut list = c.search_tv("Breaking Bad", 0, "").await.expect("search");
    assert_eq!(
        (list[0].provider, list[0].id.as_str()),
        (Provider::Tmdb, "1396")
    );
    c.complete_tv(&mut list[0]).await.expect("ids");
    assert_eq!(list[0].tvdb_id, "81189");
    let eps = c.episodes(&list[0], &[1, 2]).await.expect("episodes");
    assert_eq!(
        eps.titles.get(&(1, 2)).map(String::as_str),
        Some("El gato está en la bolsa…")
    );
    assert!(!eps.titles.contains_key(&(2, 1)));
}

#[tokio::test]
async fn scan_identify_and_rename_end_to_end() {
    let m = MetadataMock::start().await;
    let c = client(&m, Some(MOCK_TMDB_KEY), Some(MOCK_TVDB_KEY));
    let dir = tempfile::tempdir().expect("tmp");
    let root = dir.path();
    std::fs::write(root.join("Dune.2021.1080p.mkv"), b"movie").expect("write");
    std::fs::write(root.join("Alien.1979.mkv"), b"movie").expect("write");
    std::fs::write(root.join("Dune.mkv"), b"movie").expect("write");
    std::fs::create_dir_all(root.join("Breaking Bad/Season 1")).expect("mkdir");
    std::fs::write(
        root.join("Breaking Bad/Season 1/Breaking.Bad.S01E03.720p.mkv"),
        b"episode",
    )
    .expect("write");
    std::fs::write(
        root.join("Breaking Bad/Season 1/Breaking.Bad.S01E03.720p.spa.srt"),
        b"sub",
    )
    .expect("write");

    let session = tokio::sync::Mutex::new(Session::default());
    assert_eq!(
        session
            .lock()
            .await
            .scan(&[root.to_path_buf()], ScanMode::Auto),
        4
    );
    let ids: Vec<u32> = session.lock().await.views().iter().map(|v| v.id).collect();
    Session::identify(&session, &c, &ids)
        .await
        .expect("identify");

    let views = session.lock().await.views();
    let dune = views
        .iter()
        .find(|v| v.title == "Dune" && v.year == 2021)
        .expect("dune");
    assert_eq!(dune.status, Status::Ready);
    assert!(dune.auto_chosen);
    assert_eq!(
        dune.proposed.as_deref(),
        Some("Dune (2021) [tmdbid=438631] (0,00 G).mkv")
    );

    let alien = views.iter().find(|v| v.title == "Alien").expect("alien");
    assert_eq!(
        (alien.status, alien.chosen.as_ref().map(|c| c.id.as_str())),
        (Status::Ready, Some("348"))
    );

    // two 100% matches: the user has to choose
    let dune84 = views
        .iter()
        .find(|v| v.title == "Dune" && v.year == 0)
        .expect("dune.mkv");
    assert_eq!(dune84.status, Status::NeedsChoice);
    assert_eq!(dune84.candidates.len(), 2);

    let bb = views
        .iter()
        .find(|v| v.kind == MediaKind::Tv)
        .expect("show");
    assert_eq!(bb.status, Status::Ready);
    let names: Vec<&str> = bb.moves.iter().map(|m| m.to_name.as_str()).collect();
    assert_eq!(
        names,
        vec![
            "01x03 - ...And the Bag's in the River (0,00 G).mkv",
            "01x03 - ...And the Bag's in the River (0,00 G).spa.srt"
        ]
    );

    // the user picks the 1984 film by hand
    let pick = dune84
        .candidates
        .iter()
        .find(|c| c.id == "841")
        .cloned()
        .expect("841");
    Session::choose(&session, &c, &[dune84.id], pick)
        .await
        .expect("choose");
    let dune84 = session
        .lock()
        .await
        .views()
        .into_iter()
        .find(|v| v.id == dune84.id)
        .expect("dune84");
    assert_eq!((dune84.status, dune84.auto_chosen), (Status::Ready, false));

    let report = session.lock().await.rename(&ids);
    assert_eq!(
        (report.renamed, report.skipped, report.failed.len()),
        (4, 0, 0)
    );
    assert!(root.join("Dune (1984) [tmdbid=841] (0,00 G).mkv").exists());
    assert!(
        root.join("Dune (2021) [tmdbid=438631] (0,00 G).mkv")
            .exists()
    );
    assert!(
        root.join("Alien, el octavo pasajero (1979) [tmdbid=348] (0,00 G).mkv")
            .exists()
    );
    assert!(
        root.join("Breaking Bad/Season 1/01x03 - ...And the Bag's in the River (0,00 G).spa.srt")
            .exists()
    );
    assert!(!root.join("Dune.2021.1080p.mkv").exists());
}

#[tokio::test]
async fn extensionless_random_mkv_spanish_season_and_persistent_history() {
    let m = MetadataMock::start().await;
    let c = client(&m, Some(MOCK_TMDB_KEY), Some(MOCK_TVDB_KEY));
    let dir = tempfile::tempdir().expect("tmp");
    let root = dir.path();
    let history_path = root.join("renamer-history.jsonl");

    // Build a minimal real Matroska header with Segment/Info/Title = "Alien (1979)"
    // saved under a completely random EXTENSIONLESS filename!
    let mut mkv = Vec::new();
    fn ebml_el(id: u32, body: &[u8]) -> Vec<u8> {
        let mut v = Vec::new();
        let b = id.to_be_bytes();
        let skip = b.iter().position(|&x| x != 0).unwrap_or(3);
        v.extend_from_slice(&b[skip..]);
        v.push(0x01);
        v.extend_from_slice(&(body.len() as u64).to_be_bytes()[1..]);
        v.extend_from_slice(body);
        v
    }
    let info = ebml_el(0x1549_A966, &ebml_el(0x7BA9, b"Alien (1979)"));
    let tracks = ebml_el(
        0x1654_AE6B,
        &ebml_el(
            0xAE,
            &[
                ebml_el(0x83, &1u64.to_be_bytes()),
                ebml_el(0x86, b"V_MPEG4/ISO/AVC"),
                ebml_el(
                    0xE0,
                    &[
                        ebml_el(0xB0, &1920u64.to_be_bytes()),
                        ebml_el(0xBA, &1080u64.to_be_bytes()),
                    ]
                    .concat(),
                ),
            ]
            .concat(),
        ),
    );
    mkv.extend(ebml_el(0x1A45_DFA3, &ebml_el(0x4282, b"matroska")));
    mkv.extend(ebml_el(0x1853_8067, &[info, tracks].concat()));

    std::fs::write(root.join("k9x4m2p8q1z7a0b3"), &mkv).expect("write extensionless mkv");
    std::fs::create_dir_all(root.join("Breaking Bad/Temporada 1")).expect("mkdir");
    std::fs::write(root.join("Breaking Bad/Temporada 1/02.mkv"), b"ep").expect("write ep");

    let session = tokio::sync::Mutex::new(Session::with_history(history_path.clone()));
    assert_eq!(
        session
            .lock()
            .await
            .scan(&[root.to_path_buf()], ScanMode::Auto),
        2
    );
    let ids: Vec<u32> = session.lock().await.views().iter().map(|v| v.id).collect();
    Session::identify(&session, &c, &ids)
        .await
        .expect("identify");

    let views = session.lock().await.views();
    let alien = views
        .iter()
        .find(|v| v.original == "k9x4m2p8q1z7a0b3")
        .expect("random extensionless mkv");
    assert_eq!(alien.status, Status::Ready);
    assert_eq!(alien.match_source, "container_title");
    assert_eq!(alien.details.resolution, "1920x1080");
    let alien_name = match (alien.details.source, alien.details.video_codec.as_str()) {
        (super::mediainfo::MiSource::Native | super::mediainfo::MiSource::Library, "h264") => {
            "Alien, el octavo pasajero (1979) [tmdbid=348] 1080p (h264) (0,00 G).mkv"
        }
        // Some libmediainfo versions omit the codec when the synthetic AVC
        // track lacks an initialization record, but still read the dimensions.
        (super::mediainfo::MiSource::Library, "") => {
            "Alien, el octavo pasajero (1979) [tmdbid=348] 1080p (0,00 G).mkv"
        }
        (source, codec) => panic!(
            "unexpected metadata result for synthetic AVC fixture: {source:?}, codec {codec:?}"
        ),
    };
    assert_eq!(alien.proposed.as_deref(), Some(alien_name));

    let bb = views
        .iter()
        .find(|v| v.kind == MediaKind::Tv)
        .expect("spanish season tv");
    assert_eq!(bb.season, 1);
    assert_eq!(bb.episodes, vec![2]);
    assert_eq!(bb.status, Status::Ready);

    let report = session.lock().await.rename(&ids);
    assert_eq!(report.renamed, 2);
    assert!(root.join(alien_name).exists());

    // Persistent history survives even after clearing the in-memory session
    session.lock().await.clear();
    let hist = session.lock().await.history(10);
    assert_eq!(hist.len(), 2);
    assert!(hist.iter().all(|h| h.action == "rename"));
}

#[tokio::test]
async fn upload_session_proposes_names_without_renaming() {
    let m = MetadataMock::start().await;
    let c = client(&m, Some(MOCK_TMDB_KEY), Some(MOCK_TVDB_KEY));
    let dir = tempfile::tempdir().expect("tmp");
    let root = dir.path();
    std::fs::write(root.join("Dune.2021.1080p.mkv"), b"movie").expect("write");
    // already has its normalized name: still ready to upload
    std::fs::write(
        root.join("Alien, el octavo pasajero (1979) [tmdbid=348] (0,00 G).mkv"),
        b"movie",
    )
    .expect("write");
    std::fs::create_dir_all(root.join("Breaking Bad/Season 1")).expect("mkdir");
    std::fs::write(
        root.join("Breaking Bad/Season 1/Breaking.Bad.S01E03.720p.mkv"),
        b"episode",
    )
    .expect("write");
    std::fs::write(
        root.join("Breaking Bad/Season 1/Breaking.Bad.S01E03.720p.spa.srt"),
        b"sub",
    )
    .expect("write");

    let session = tokio::sync::Mutex::new(Session::for_upload());
    session
        .lock()
        .await
        .scan(&[root.to_path_buf()], ScanMode::Auto);
    let ids: Vec<u32> = session.lock().await.views().iter().map(|v| v.id).collect();
    Session::identify(&session, &c, &ids)
        .await
        .expect("identify");
    // no audio language in these files: nothing is uploadable yet
    let views = session.lock().await.views();
    assert!(
        views
            .iter()
            .all(|v| v.status == Status::Error && v.problem.as_deref() == Some("no_language")),
        "{views:#?}"
    );
    for v in &views {
        session
            .lock()
            .await
            .set_languages(v.id, vec!["spa".into()])
            .expect("languages");
    }
    let views = session.lock().await.views();
    assert!(
        views.iter().all(|v| v.status == Status::Ready),
        "{views:#?}"
    );

    let s = session.lock().await;
    let dune = views.iter().find(|v| v.title == "Dune").expect("dune");
    let plan = s.upload_plan(dune.id).expect("dune plan");
    assert_eq!(plan.title, "Dune (2021) [tmdbid=438631] [spa] (0,00 G)");
    assert!(plan.folder.is_empty());
    assert_eq!(
        plan.files,
        vec![(
            root.join("Dune.2021.1080p.mkv"),
            "Dune (2021) [tmdbid=438631] [spa] (0,00 G).mkv".to_string()
        )]
    );

    let bb = views
        .iter()
        .find(|v| v.kind == MediaKind::Tv)
        .expect("show");
    let plan = s.upload_plan(bb.id).expect("bb plan");
    assert_eq!(plan.folder.len(), 2);
    assert!(
        plan.folder[0].starts_with("Breaking Bad (2008)"),
        "{:?}",
        plan.folder
    );
    assert!(
        plan.folder[1].starts_with("Temporada 1"),
        "{:?}",
        plan.folder
    );
    assert_eq!(
        plan.title,
        format!(
            "{} - 01x03 - ...And the Bag's in the River [spa] (0,00 G)",
            plan.folder[0]
        )
    );
    let names: Vec<&str> = plan.files.iter().map(|(_, n)| n.as_str()).collect();
    assert_eq!(
        names,
        vec![
            "01x03 - ...And the Bag's in the River [spa] (0,00 G).mkv",
            "01x03 - ...And the Bag's in the River [spa] (0,00 G).spa.srt"
        ]
    );
    drop(s);

    // nothing was renamed, and renaming is refused in this session
    let report = session.lock().await.rename(&ids);
    assert_eq!(report.renamed, 0);
    assert!(root.join("Dune.2021.1080p.mkv").exists());
    assert!(
        root.join("Breaking Bad/Season 1/Breaking.Bad.S01E03.720p.mkv")
            .exists()
    );
}
