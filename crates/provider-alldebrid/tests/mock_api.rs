use futures::StreamExt;
use reborn_core::Secret;
use reborn_provider_alldebrid::{AllDebridConfig, AllDebridProvider};
use reborn_providers::net_guard::NetPolicy;
use reborn_providers::{SourceError, SourceProvider};
use reborn_testkit::alldebrid_mock::{AllDebridMock, MOCK_API_KEY, MockLink, MockMagnet};
use reborn_testkit::http_origin::{FileSpec, HttpOrigin};
use reborn_testkit::synthetic;
use serde_json::json;
use std::sync::atomic::Ordering;
use std::time::Duration;

fn provider(mock: &AllDebridMock, key: &str) -> AllDebridProvider {
    let mut cfg = AllDebridConfig::new(Secret::new(key));
    cfg.base_url = mock.base_url();
    cfg.policy = NetPolicy::LOCAL_TESTING;
    cfg.delayed_poll_interval = Duration::from_millis(20);
    AllDebridProvider::new(cfg).unwrap()
}

async fn read_all(
    p: &AllDebridProvider,
    link: &reborn_providers::ResolvedLink,
    i: usize,
) -> Vec<u8> {
    let src = p.open_file(link, i).await.unwrap();
    let mut o = src.open(0).await.unwrap();
    let mut v = vec![];
    while let Some(c) = o.stream.next().await {
        v.extend_from_slice(&c.unwrap());
    }
    v
}

#[tokio::test]
async fn validates_api_key() {
    let m = AllDebridMock::start().await;
    let acc = provider(&m, MOCK_API_KEY).client().account().await.unwrap();
    assert!(acc.is_premium);
    assert_eq!(
        acc.premium_until,
        Some(1_999_999_999),
        "string premiumUntil is accepted"
    );
    let e = provider(&m, "wrong-key")
        .client()
        .account()
        .await
        .unwrap_err();
    assert!(
        matches!(e, SourceError::Auth(_)) && e.is_account_problem(),
        "{e:?}"
    );
}

#[tokio::test]
async fn account_restrictions_stop_the_worker() {
    let m = AllDebridMock::start().await;
    *m.state.account_error.lock().unwrap() = Some("AUTH_BLOCKED".into());
    let e = provider(&m, MOCK_API_KEY)
        .client()
        .account()
        .await
        .unwrap_err();
    assert!(matches!(e, SourceError::AccountRestricted(_)) && e.is_account_problem());
    *m.state.account_error.lock().unwrap() = Some("MUST_BE_PREMIUM".into());
    assert!(
        provider(&m, MOCK_API_KEY)
            .client()
            .account()
            .await
            .unwrap_err()
            .is_account_problem()
    );
}

#[tokio::test]
async fn resolves_hoster_link_and_streams() {
    let m = AllDebridMock::start().await;
    let o = HttpOrigin::start().await;
    let mut file = FileSpec::new(50_000, 5);
    file.expected_user_agent = Some("JDownloader 49866");
    let url = o.add("dl1", file);
    m.add_link(
        "https://hoster.example/f/1",
        MockLink {
            filename: "Doc.pdf".into(),
            size: 50_000,
            download_urls: vec![url],
            delayed_polls: 0,
            error: None,
        },
    );
    let p = provider(&m, MOCK_API_KEY);
    let r = p
        .resolve("https://www.hoster.example/f/1?utm_source=x")
        .await;
    // infos is called with the original link; our mock only knows the canonical one
    assert!(r.is_err());
    let r = p.resolve("https://hoster.example/f/1").await.unwrap();
    assert_eq!(r.files.len(), 1);
    assert_eq!(r.files[0].name, "Doc.pdf");
    assert_eq!(r.files[0].size, Some(50_000));
    assert_eq!(r.normalized_link, "https://hoster.example/f/1");
    assert_eq!(r.source_id, None);
    assert_eq!(read_all(&p, &r, 0).await, synthetic::bytes(5, 0, 50_000));
}

#[tokio::test]
async fn delayed_links_are_polled() {
    let m = AllDebridMock::start().await;
    let o = HttpOrigin::start().await;
    let url = o.add("dl2", FileSpec::new(1000, 6));
    m.add_link(
        "https://h.example/d",
        MockLink {
            filename: "a".into(),
            size: 1000,
            download_urls: vec![url],
            delayed_polls: 3,
            error: None,
        },
    );
    let p = provider(&m, MOCK_API_KEY);
    let r = p.resolve("https://h.example/d").await.unwrap();
    assert_eq!(read_all(&p, &r, 0).await, synthetic::bytes(6, 0, 1000));
}

#[tokio::test]
async fn expired_download_url_is_refreshed() {
    let m = AllDebridMock::start().await;
    let o = HttpOrigin::start().await;
    let good = o.add("dl3", FileSpec::new(2000, 7));
    let expired = o.url("expired-token"); // 404 → Expired
    m.add_link(
        "https://h.example/e",
        MockLink {
            filename: "e".into(),
            size: 2000,
            download_urls: vec![expired, good],
            delayed_polls: 0,
            error: None,
        },
    );
    let p = provider(&m, MOCK_API_KEY);
    let r = p.resolve("https://h.example/e").await.unwrap();
    assert_eq!(read_all(&p, &r, 0).await, synthetic::bytes(7, 0, 2000));
    assert_eq!(m.unlock_count("https://h.example/e"), 2);
}

#[tokio::test]
async fn redirectors_expand_to_multiple_files() {
    let m = AllDebridMock::start().await;
    m.add_link(
        "https://h.example/p1",
        MockLink {
            filename: "set.part1.rar".into(),
            size: 10,
            download_urls: vec![],
            delayed_polls: 0,
            error: None,
        },
    );
    m.add_link(
        "https://h.example/p2",
        MockLink {
            filename: "set.part2.rar".into(),
            size: 20,
            download_urls: vec![],
            delayed_polls: 0,
            error: None,
        },
    );
    m.add_redirector(
        "https://folder.example/x",
        vec!["https://h.example/p1".into(), "https://h.example/p2".into()],
    );
    let r = provider(&m, MOCK_API_KEY)
        .resolve("https://folder.example/x")
        .await
        .unwrap();
    let names: Vec<_> = r.files.iter().map(|f| f.name.as_str()).collect();
    assert_eq!(names, vec!["set.part1.rar", "set.part2.rar"]);
}

#[tokio::test]
async fn link_errors_are_mapped() {
    let m = AllDebridMock::start().await;
    m.add_link(
        "https://h.example/down",
        MockLink {
            filename: "x".into(),
            size: 1,
            download_urls: vec![],
            delayed_polls: 0,
            error: Some("LINK_DOWN".into()),
        },
    );
    let p = provider(&m, MOCK_API_KEY);
    assert!(matches!(
        p.resolve("https://h.example/down").await,
        Err(SourceError::Unavailable(_))
    ));
    assert!(matches!(
        p.resolve("https://unknown.example/z").await,
        Err(SourceError::Unsupported(_))
    ));
    assert!(matches!(
        p.resolve("not a link").await,
        Err(SourceError::Unsupported(_))
    ));
}

#[tokio::test]
async fn infos_link_down_is_confirmed_by_unlock() {
    let m = AllDebridMock::start().await;
    m.add_link(
        "https://h.example/alive",
        MockLink {
            filename: "movie.mkv".into(),
            size: 42,
            download_urls: vec!["http://127.0.0.1:1/movie.mkv".into()],
            delayed_polls: 0,
            error: None,
        },
    );
    m.set_infos_error("https://h.example/alive", "LINK_DOWN");
    let r = provider(&m, MOCK_API_KEY)
        .resolve("https://h.example/alive")
        .await
        .unwrap();
    assert_eq!(r.files.len(), 1);
    assert_eq!(r.files[0].name, "movie.mkv");
    assert_eq!(r.files[0].size, Some(42));
}

#[tokio::test]
async fn magnet_with_folders() {
    let m = AllDebridMock::start().await;
    let o = HttpOrigin::start().await;
    let u1 = o.add("m1", FileSpec::new(300, 1));
    m.add_link(
        "https://ad.example/l/a",
        MockLink {
            filename: "a.mkv".into(),
            size: 300,
            download_urls: vec![u1],
            delayed_polls: 0,
            error: None,
        },
    );
    let hash = "c12fe1c06bba254a9dc9f519b335aa7c1367a88a";
    m.add_magnet(MockMagnet {
        id: 42,
        hash: hash.into(),
        name: "Pack".into(),
        size: 400,
        status_code: 4,
        files: json!([
            {"n": "Pack", "e": [
                {"n": "a.mkv", "s": 300, "l": "https://ad.example/l/a"},
                {"n": "Subs", "e": [{"n": "a.srt", "s": 100, "l": "https://ad.example/l/b"}]}
            ]}
        ]),
    });
    let p = provider(&m, MOCK_API_KEY);
    let r = p
        .resolve(&format!(
            "magnet:?xt=urn:btih:{}&dn=Pack",
            hash.to_uppercase()
        ))
        .await
        .unwrap();
    assert_eq!(r.source_id.as_deref(), Some(&*format!("btih:{hash}")));
    assert_eq!(r.files.len(), 2);
    assert_eq!(r.files[0].path, vec!["Pack".to_string()]);
    assert_eq!(
        r.files[1].path,
        vec!["Pack".to_string(), "Subs".to_string()]
    );
    assert_eq!(r.files[1].size, Some(100));
    assert_eq!(read_all(&p, &r, 0).await, synthetic::bytes(1, 0, 300));
}

#[tokio::test]
async fn magnet_not_ready_is_temporary() {
    let m = AllDebridMock::start().await;
    m.add_magnet(MockMagnet {
        id: 7,
        hash: "aa".repeat(20),
        name: "x".into(),
        size: 1,
        status_code: 1,
        files: json!([]),
    });
    let e = provider(&m, MOCK_API_KEY)
        .resolve(&"aa".repeat(20))
        .await
        .unwrap_err();
    assert!(
        matches!(e, SourceError::Temporary(_)) && e.is_transient(),
        "{e:?}"
    );
}

#[tokio::test]
async fn rate_limit_and_invalid_responses() {
    let m = AllDebridMock::start().await;
    let p = provider(&m, MOCK_API_KEY);
    m.state.force_429.store(1, Ordering::SeqCst);
    let e = p.client().account().await.unwrap_err();
    assert!(
        matches!(
            e,
            SourceError::RateLimited {
                retry_after_secs: Some(1)
            }
        ),
        "{e:?}"
    );
    m.state.invalid_json_next.store(true, Ordering::SeqCst);
    assert!(matches!(
        p.client().account().await,
        Err(SourceError::Unexpected(_))
    ));
    assert!(p.client().account().await.is_ok());
}

#[tokio::test]
async fn api_key_never_in_url_and_strict_policy_blocks_mock() {
    // With the production policy, a plain-HTTP local API endpoint is refused.
    let m = AllDebridMock::start().await;
    let mut cfg = AllDebridConfig::new(Secret::new(MOCK_API_KEY));
    cfg.base_url = m.base_url();
    assert!(matches!(
        AllDebridProvider::new(cfg),
        Err(SourceError::Blocked(_))
    ));
    let dbg = format!("{:?}", AllDebridConfig::new(Secret::new("supersecret")));
    assert!(!dbg.contains("supersecret"));
}

const AD_PLACEHOLDER: &str = "alldebrid.com for a fast premium link generator";

#[tokio::test]
async fn placeholder_name_is_replaced_by_the_real_one() {
    let m = AllDebridMock::start().await;
    let o = HttpOrigin::start().await;
    let p = provider(&m, MOCK_API_KEY);
    let add = |link: &str, url: String| {
        m.add_link(
            link,
            MockLink {
                filename: AD_PLACEHOLDER.into(),
                size: 1000,
                download_urls: vec![url],
                delayed_polls: 0,
                error: None,
            },
        )
    };
    // 1. link/unlock has the real name
    add("https://h.example/a", o.add("a", FileSpec::new(1000, 1)));
    m.set_unlock_filename("https://h.example/a", "Atmósfera cero (1981).mkv");
    // 2. only Content-Disposition has it
    let mut spec = FileSpec::new(1000, 2);
    spec.content_disposition = Some("attachment; filename*=UTF-8''Pel%C3%ADcula.mkv".into());
    add("https://h.example/b", o.add("b", spec));
    // 3. only the download URL path has it
    add(
        "https://h.example/c",
        o.add("Serie.S01E01.mkv", FileSpec::new(1000, 3)),
    );
    // 4. nothing better anywhere: generic name, never the advertising text
    add(
        "https://h.example/d",
        o.add("alldebrid.com", FileSpec::new(1000, 4)),
    );

    for (link, want) in [
        ("https://h.example/a", "Atmósfera cero (1981).mkv"),
        ("https://h.example/b", "Película.mkv"),
        ("https://h.example/c", "Serie.S01E01.mkv"),
        ("https://h.example/d", "file"),
    ] {
        let r = p.resolve(link).await.unwrap();
        assert_eq!(r.files[0].name, want, "{link}");
    }
    // A normal single-file hoster link unlocks once during resolve and reuses
    // that URL when streaming (1 API call total, never a second unlock).
    m.add_link(
        "https://h.example/e",
        MockLink {
            filename: "Normal.mkv".into(),
            size: 1000,
            download_urls: vec![o.add("e", FileSpec::new(1000, 5))],
            delayed_polls: 0,
            error: None,
        },
    );
    let before = m.state.requests.load(Ordering::SeqCst);
    let r = p.resolve("https://h.example/e").await.unwrap();
    assert_eq!(r.files[0].name, "Normal.mkv");
    assert_eq!(read_all(&p, &r, 0).await, synthetic::bytes(5, 0, 1000));
    assert_eq!(m.unlock_count("https://h.example/e"), 1);
    assert_eq!(m.state.requests.load(Ordering::SeqCst) - before, 1);
}

#[tokio::test]
async fn link_down_costs_a_single_api_request() {
    let m = AllDebridMock::start().await;
    m.add_link(
        "https://h.example/dead",
        MockLink {
            filename: "dead.mkv".into(),
            size: 1,
            download_urls: vec![],
            delayed_polls: 0,
            error: Some("LINK_DOWN".into()),
        },
    );
    let p = provider(&m, MOCK_API_KEY);
    let before = m.state.requests.load(Ordering::SeqCst);
    assert!(matches!(
        p.resolve("https://h.example/dead").await,
        Err(SourceError::Unavailable(_))
    ));
    assert_eq!(m.state.requests.load(Ordering::SeqCst) - before, 1);
}

/// Minimal local HTTP/1.1 stub for testing endpoint-specific responses without
/// adding new dev-dependencies.
async fn start_stub(handler: impl Fn(&str) -> (u16, String) + Send + Sync + 'static) -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handler = std::sync::Arc::new(handler);
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let h = std::sync::Arc::clone(&handler);
            tokio::spawn(async move {
                let mut buf = vec![0u8; 8192];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let path = req
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("/");
                let (status, body) = h(path);
                let reason = match status {
                    200 => "OK",
                    429 => "Too Many Requests",
                    _ => "Error",
                };
                let extra = if status == 429 {
                    "Retry-After: 2\r\n"
                } else {
                    ""
                };
                let resp = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            });
        }
    });
    format!("http://{addr}")
}

#[tokio::test]
async fn confirm_by_unlock_and_redirector_preserve_transient_and_account_errors() {
    // 1. infos reports LINK_DOWN, unlock gets 429 -> must return RateLimited, not Unavailable.
    let base_429 = start_stub(|path| match path {
        "/v4/link/infos" => (
            200,
            json!({"status":"success","data":{"infos":[{"link":"https://h.example/x","error":{"code":"LINK_DOWN","message":"down"}}]}}).to_string(),
        ),
        "/v4/link/unlock" => (429, String::new()),
        _ => (404, String::new()),
    })
    .await;
    let mut cfg = AllDebridConfig::new(Secret::new(MOCK_API_KEY));
    cfg.base_url = base_429;
    cfg.policy = NetPolicy::LOCAL_TESTING;
    let p = AllDebridProvider::new(cfg).unwrap();
    let e = p.resolve("https://h.example/x").await.unwrap_err();
    assert!(
        matches!(e, SourceError::RateLimited { .. }) && e.is_transient(),
        "{e:?}"
    );

    // 2. infos reports LINK_DOWN, unlock returns AUTH_BLOCKED -> must return AccountRestricted.
    let base_blocked = start_stub(|path| match path {
        "/v4/link/infos" => (
            200,
            json!({"status":"success","data":{"infos":[{"link":"https://h.example/x","error":{"code":"LINK_DOWN","message":"down"}}]}}).to_string(),
        ),
        "/v4/link/unlock" => (
            200,
            json!({"status":"error","error":{"code":"AUTH_BLOCKED","message":"confirm ip"}}).to_string(),
        ),
        _ => (404, String::new()),
    })
    .await;
    let mut cfg = AllDebridConfig::new(Secret::new(MOCK_API_KEY));
    cfg.base_url = base_blocked;
    cfg.policy = NetPolicy::LOCAL_TESTING;
    let p = AllDebridProvider::new(cfg).unwrap();
    let e = p.resolve("https://h.example/x").await.unwrap_err();
    assert!(
        matches!(e, SourceError::AccountRestricted(_)) && e.is_account_problem(),
        "{e:?}"
    );

    // 3. unlock/infos reports LINK_HOST_NOT_SUPPORTED, redirector gets 429 -> must return RateLimited.
    let base_redir = start_stub(|path| match path {
        "/v4/link/unlock" => (
            200,
            json!({"status":"error","error":{"code":"LINK_HOST_NOT_SUPPORTED","message":"no"}}).to_string(),
        ),
        "/v4/link/infos" => (
            200,
            json!({"status":"success","data":{"infos":[{"link":"https://folder.example/x","error":{"code":"LINK_HOST_NOT_SUPPORTED","message":"no"}}]}}).to_string(),
        ),
        "/v4/link/redirector" => (429, String::new()),
        _ => (404, String::new()),
    })
    .await;
    let mut cfg = AllDebridConfig::new(Secret::new(MOCK_API_KEY));
    cfg.base_url = base_redir;
    cfg.policy = NetPolicy::LOCAL_TESTING;
    let p = AllDebridProvider::new(cfg).unwrap();
    let e = p.resolve("https://folder.example/x").await.unwrap_err();
    assert!(
        matches!(e, SourceError::RateLimited { .. }) && e.is_transient(),
        "{e:?}"
    );
}

#[tokio::test]
async fn missing_infos_size_falls_back_to_unlock_and_http_headers() {
    let origin = HttpOrigin::start().await;
    let dl_url = origin.add("movie.mkv", FileSpec::new(12_345, 9));

    // Case 1: infos omits size, unlock provides filesize.
    let url_for_unlock = dl_url.clone();
    let base1 = start_stub(move |path| match path {
        "/v4/link/infos" => (
            200,
            json!({"status":"success","data":{"infos":[{"link":"https://h.example/m1","filename":"movie.mkv"}]}}).to_string(),
        ),
        "/v4/link/unlock" => (
            200,
            json!({"status":"success","data":{"link":url_for_unlock,"filename":"movie.mkv","filesize":12345}}).to_string(),
        ),
        _ => (404, String::new()),
    })
    .await;
    let mut cfg = AllDebridConfig::new(Secret::new(MOCK_API_KEY));
    cfg.base_url = base1;
    cfg.policy = NetPolicy::LOCAL_TESTING;
    let p = AllDebridProvider::new(cfg).unwrap();
    let r = p.resolve("https://h.example/m1").await.unwrap();
    assert_eq!(r.files[0].name, "movie.mkv");
    assert_eq!(r.files[0].size, Some(12_345));

    // Case 2: both infos and unlock omit size -> falls back to HTTP Content-Length.
    let url_for_http = dl_url.clone();
    let base2 = start_stub(move |path| match path {
        "/v4/link/infos" => (
            200,
            json!({"status":"success","data":{"infos":[{"link":"https://h.example/m2","filename":"movie.mkv"}]}}).to_string(),
        ),
        "/v4/link/unlock" => (
            200,
            json!({"status":"success","data":{"link":url_for_http,"filename":"movie.mkv"}}).to_string(),
        ),
        _ => (404, String::new()),
    })
    .await;
    let mut cfg = AllDebridConfig::new(Secret::new(MOCK_API_KEY));
    cfg.base_url = base2;
    cfg.policy = NetPolicy::LOCAL_TESTING;
    let p = AllDebridProvider::new(cfg).unwrap();
    let r = p.resolve("https://h.example/m2").await.unwrap();
    assert_eq!(r.files[0].name, "movie.mkv");
    assert_eq!(r.files[0].size, Some(12_345));
}
