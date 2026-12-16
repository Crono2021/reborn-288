use super::app;
use crate::web::auth::AuthState;
use axum::body::{Body, to_bytes};
use axum::extract::ConnectInfo;
use axum::http::{Method, Request, StatusCode};
use reborn_core::{ByteRate, ByteSize, Secret};
use reborn_providers::net_guard::NetPolicy;
use reborn_testkit::alldebrid_mock::{AllDebridMock, MOCK_API_KEY, MockLink};
use reborn_testkit::coordinator_mock::CoordinatorMock;
use reborn_testkit::http_origin::{FileSpec, HttpOrigin};
use reborn_testkit::nntp_server::{MockNntp, MockNntpConfig};
use reborn_worker::secrets::{EnvSecretStore, LayeredStore, SecretStore, names};
use reborn_worker::service::LocalService;
use reborn_worker::{Paths, UsenetProfile, WorkerConfig, WorkerContext};
use serde_json::{Value, json};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;
use tempfile::TempDir;
use tower::ServiceExt;

const HOST: &str = "127.0.0.1:8484";
const NNTP_PASSWORD: &str = "test-nntp-password";

async fn mock_nntp() -> MockNntp {
    MockNntp::start(MockNntpConfig {
        credentials: Some(("user".into(), NNTP_PASSWORD.into())),
        ..Default::default()
    })
    .await
}

struct Client {
    app: axum::Router,
    cookie: Option<String>,
    csrf: Option<String>,
}

impl Client {
    fn new(app: axum::Router) -> Self {
        Self {
            app,
            cookie: None,
            csrf: None,
        }
    }

    fn request(
        &self,
        method: Method,
        path: &str,
        body: Option<Value>,
        csrf: bool,
    ) -> Request<Body> {
        let mut builder = Request::builder()
            .method(method)
            .uri(path)
            .header("host", HOST);
        if let Some(cookie) = &self.cookie {
            builder = builder.header("cookie", cookie);
        }
        if csrf && let Some(token) = &self.csrf {
            builder = builder.header("x-csrf-token", token);
        }
        let body = if let Some(value) = body {
            builder = builder.header("content-type", "application/json");
            Body::from(value.to_string())
        } else {
            Body::empty()
        };
        let mut request = builder.body(body).unwrap();
        request.extensions_mut().insert(ConnectInfo(SocketAddr::new(
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            55_555,
        )));
        request
    }

    async fn send(
        &self,
        method: Method,
        path: &str,
        body: Option<Value>,
        csrf: bool,
    ) -> axum::response::Response {
        self.app
            .clone()
            .oneshot(self.request(method, path, body, csrf))
            .await
            .unwrap()
    }

    async fn json(response: axum::response::Response) -> (StatusCode, Value) {
        let status = response.status();
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    async fn bootstrap(&mut self) {
        let response = self.send(Method::GET, "/api/session", None, false).await;
        assert_eq!(response.status(), StatusCode::OK);
        if let Some(value) = response
            .headers()
            .get("set-cookie")
            .and_then(|v| v.to_str().ok())
        {
            self.cookie = Some(value.split(';').next().unwrap().to_owned());
        }
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let value: Value = serde_json::from_slice(&bytes).unwrap();
        self.csrf = value.get("csrf").and_then(Value::as_str).map(str::to_owned);
        assert!(self.csrf.as_deref().is_some_and(|s| !s.is_empty()));
    }

    async fn command(&self, command: &str, args: Value) -> (StatusCode, Value) {
        Self::json(
            self.send(Method::POST, &format!("/api/{command}"), Some(args), true)
                .await,
        )
        .await
    }
}

/// The coordinator's worker protocol (the real coordinator lives in its own
/// repository, which runs the worker end to end against it).
async fn coordinator() -> CoordinatorMock {
    CoordinatorMock::start().await
}

#[tokio::test]
async fn cli_enrollment_without_keyring_persists_private_token_and_config() {
    let coord = coordinator().await;
    let temp = tempfile::tempdir().unwrap();
    let secrets = Arc::new(LayeredStore {
        env: EnvSecretStore,
        keyring: None,
        session: Default::default(),
    });
    let mut ctx = WorkerContext::open(
        Paths::under(temp.path()),
        WorkerConfig::default(),
        secrets.clone(),
    )
    .unwrap();
    let first_enrollment = Secret::new(coord.enrollment_token());
    crate::enroll_coordinator(
        &mut ctx,
        &secrets,
        &coord.url,
        "headless",
        &first_enrollment,
        false,
    )
    .await
    .unwrap();
    let token_path = temp.path().join(names::COORDINATOR_TOKEN);
    let first_token = Secret::new(std::fs::read_to_string(&token_path).unwrap());
    let first_config = std::fs::read(&ctx.paths.config_file).unwrap();
    let enrollment = Secret::new(coord.enrollment_token());

    let error = crate::enroll_coordinator(
        &mut ctx,
        &secrets,
        &coord.url,
        "headless",
        &enrollment,
        false,
    )
    .await
    .unwrap_err();
    assert!(error.contains("already exists"));
    assert!(error.contains("--force"));
    assert!(!error.contains(first_token.expose()));
    assert!(!error.contains(enrollment.expose()));
    assert!(std::fs::read_to_string(&token_path).unwrap() == first_token.expose());
    assert_eq!(std::fs::read(&ctx.paths.config_file).unwrap(), first_config);
    assert_eq!(coord.worker_count(), 1);

    // The failed attempt left the same enrollment token usable.
    crate::enroll_coordinator(
        &mut ctx,
        &secrets,
        &coord.url,
        "headless",
        &enrollment,
        true,
    )
    .await
    .unwrap();
    let token = Secret::new(std::fs::read_to_string(&token_path).unwrap());
    assert_ne!(token, first_token);
    assert!(token.expose().starts_with("wkr_"));
    assert_eq!(token.expose(), token.expose().trim());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&token_path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    let config = WorkerConfig::load(&ctx.paths.config_file).unwrap();
    assert!(config.coordinator.enabled);
    assert_eq!(config.coordinator.url.as_deref(), Some(coord.url.as_str()));
    assert!(config.coordinator.consent_at.is_some());
    let id = coord.authenticate(token.expose()).unwrap();
    assert_eq!(config.coordinator.worker_id, Some(id));
    assert!(
        !std::fs::read_to_string(&ctx.paths.config_file)
            .unwrap()
            .contains(token.expose())
    );
}

#[allow(clippy::field_reassign_with_default)]
async fn service(
    temp: &TempDir,
    alldebrid: &AllDebridMock,
    nntp: &MockNntp,
) -> (Arc<LocalService>, Arc<LayeredStore>) {
    let secrets = Arc::new(LayeredStore {
        env: EnvSecretStore,
        keyring: None,
        session: Default::default(),
    });
    secrets
        .session
        .set(names::ALLDEBRID_API_KEY, &Secret::new(MOCK_API_KEY))
        .unwrap();
    secrets
        .session
        .set(
            &names::usenet_password("source"),
            &Secret::new(NNTP_PASSWORD),
        )
        .unwrap();
    secrets
        .session
        .set(
            &names::usenet_password("destination"),
            &Secret::new(NNTP_PASSWORD),
        )
        .unwrap();

    let mut config = WorkerConfig::default();
    config.source = None;
    config.source_usenet_profile = Some("source".into());
    config.usenet_profiles = vec![
        UsenetProfile {
            name: "source".into(),
            host: "127.0.0.1".into(),
            port: nntp.addr.port(),
            tls: false,
            username: Some("user".into()),
            max_connections: 2,
            usage_percent: 100,
            newsgroups: vec!["alt.binaries.test".into()],
            segment_size: ByteSize(16_384),
            ca_pem: None,
            role: None,
            enabled: true,
        },
        UsenetProfile {
            name: "destination".into(),
            host: "127.0.0.1".into(),
            port: nntp.addr.port(),
            tls: false,
            username: Some("user".into()),
            max_connections: 2,
            usage_percent: 100,
            newsgroups: vec!["alt.binaries.test".into()],
            segment_size: ByteSize(16_384),
            ca_pem: None,
            role: None,
            enabled: true,
        },
    ];
    config.active_usenet_profile = Some("destination".into());
    config.limits.buffer_budget = ByteSize(4 * 1024 * 1024);
    config.limits.upload = ByteRate::UNLIMITED;
    config.output_dir = Some(temp.path().join("output"));

    let mut ctx = WorkerContext::open(Paths::under(temp.path()), config, secrets.clone()).unwrap();
    ctx.overrides.alldebrid_base_url = Some(alldebrid.base_url());
    ctx.overrides.policy = NetPolicy::LOCAL_TESTING;
    ctx.overrides.retry_base = Duration::from_millis(10);
    ctx.overrides.schedule_tick = Duration::from_millis(50);
    let service = Arc::new(LocalService::from_context(ctx, secrets.clone(), true).unwrap());
    (service, secrets)
}

fn router(service: Arc<LocalService>) -> axum::Router {
    let auth = AuthState::new(None, false, false, [HOST.to_owned()]).unwrap();
    app(service, auth)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn session_protects_routes_and_api_commands_use_simulated_services() {
    let temp = tempfile::tempdir().unwrap();
    let ad = AllDebridMock::start().await;
    let origin = HttpOrigin::start().await;
    let nntp = mock_nntp().await;
    let coord = coordinator().await;
    let (worker_id, worker_token) = coord.register_worker("web-worker");
    let (service, secrets) = service(&temp, &ad, &nntp).await;
    secrets
        .session
        .set(names::COORDINATOR_TOKEN, &Secret::new(worker_token.clone()))
        .unwrap();

    let hoster_link = "https://hoster.example/mock-file";
    let download = origin.add("mock-file", FileSpec::new(65_537, 414));
    ad.add_link(
        hoster_link,
        MockLink {
            filename: "mock-file.bin".into(),
            size: 65_537,
            download_urls: vec![download],
            delayed_polls: 0,
            error: None,
        },
    );
    coord.enqueue(hoster_link);

    let mut client = Client::new(router(Arc::clone(&service)));
    // The browser receives a session cookie and a CSRF token before commands.
    let missing_cookie = client
        .send(Method::POST, "/api/overview", Some(json!({})), false)
        .await;
    assert_eq!(missing_cookie.status(), StatusCode::UNAUTHORIZED);
    client.bootstrap().await;
    assert_eq!(
        client
            .send(Method::POST, "/api/overview", Some(json!({})), false)
            .await
            .status(),
        StatusCode::FORBIDDEN
    );

    let (status, overview) = client.command("overview", json!({})).await;
    assert_eq!(status, StatusCode::OK, "{overview}");
    assert_eq!(overview["keyring_available"], false);
    let (status, current) = client.command("get_config", json!({})).await;
    assert_eq!(status, StatusCode::OK, "{current}");
    let serialized = current.to_string();
    for secret in [MOCK_API_KEY, NNTP_PASSWORD, worker_token.as_str()] {
        assert!(
            !serialized.contains(secret),
            "configuration leaked a secret"
        );
    }

    let mut next = current;
    next["nick"] = json!("route-test");
    let (status, result) = client
        .command("save_config", json!({"config": next, "restart": false}))
        .await;
    assert_eq!(status, StatusCode::OK, "{result}");
    let (status, ad_check) = client.command("check_alldebrid", json!({})).await;
    assert_eq!(status, StatusCode::OK, "{ad_check}");
    let (status, source_check) = client
        .command("check_usenet", json!({"role":"source"}))
        .await;
    assert_eq!(status, StatusCode::OK, "{source_check}");
    assert_eq!(source_check["authenticated"], true);
    let (status, dest_check) = client
        .command("check_usenet", json!({"role":"destination"}))
        .await;
    assert_eq!(status, StatusCode::OK, "{dest_check}");
    assert_eq!(dest_check["posting_allowed"], true);

    // Empty token selects the headless existing-worker-token path. The local
    // coordinator speaks the real worker protocol; every service is a mock.
    let (status, joined) = client
        .command(
            "coordinator_join",
            json!({
                "url": coord.url, "token": "", "name": "web-worker", "consent": true,
            }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{joined}");
    assert!(joined.as_str().is_some());
    let saved = WorkerConfig::load(&Paths::under(temp.path()).config_file).unwrap();
    assert!(saved.coordinator.enabled);
    assert!(saved.coordinator.consent_at.is_some());
    assert_eq!(saved.coordinator.worker_id, None);

    // Changing the address keeps the token. Another coordinator does not
    // know it, so it is rejected and the saved address stays as it was.
    let other = coordinator().await;
    let (status, refused) = client
        .command("coordinator_set_url", json!({ "url": other.url }))
        .await;
    assert_ne!(status, StatusCode::OK, "{refused}");
    let saved = WorkerConfig::load(&Paths::under(temp.path()).config_file).unwrap();
    assert_eq!(saved.coordinator.url.as_deref(), Some(coord.url.as_str()));
    // The same coordinator under another name (a new domain) is accepted,
    // and the transfer below runs through the new address.
    let renamed = coord.url.replace("127.0.0.1", "localhost");
    assert_ne!(renamed, coord.url);
    let (status, changed) = client
        .command("coordinator_set_url", json!({ "url": renamed }))
        .await;
    assert_eq!(status, StatusCode::OK, "{changed}");
    let saved = WorkerConfig::load(&Paths::under(temp.path()).config_file).unwrap();
    assert_eq!(saved.coordinator.url.as_deref(), Some(renamed.as_str()));
    assert!(saved.coordinator.enabled);
    assert!(saved.coordinator.consent_at.is_some());
    let (status, overview) = client.command("overview", json!({})).await;
    assert_eq!(status, StatusCode::OK, "{overview}");
    assert_eq!(overview["coordinator_url"], json!(renamed));

    let (status, started) = client.command("worker_start", json!({})).await;
    assert_eq!(status, StatusCode::OK, "{started}");

    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        if coord.completed().len() == 1 {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "mock transfer did not finish"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(
        nntp.state
            .posts_accepted
            .load(std::sync::atomic::Ordering::SeqCst)
            > 0
    );

    let (status, stopped) = client.command("worker_stop", json!({})).await;
    assert_eq!(status, StatusCode::OK, "{stopped}");
    let (status, left) = client.command("coordinator_leave", json!({})).await;
    assert_eq!(status, StatusCode::OK, "{left}");
    assert_eq!(coord.authenticate(&worker_token), Some(worker_id));
    service.shutdown().await;
}

#[tokio::test]
async fn authenticated_session_requires_csrf_and_rejects_untrusted_host() {
    let temp = tempfile::tempdir().unwrap();
    let ad = AllDebridMock::start().await;
    let nntp = mock_nntp().await;
    let (service, _) = service(&temp, &ad, &nntp).await;
    let password = Secret::new("fake-test-password");
    let auth = AuthState::new(Some(&password), false, false, [HOST.to_owned()]).unwrap();
    let app = app(Arc::clone(&service), auth);
    let mut client = Client::new(app);

    client.bootstrap().await;
    let (status, session) =
        Client::json(client.send(Method::GET, "/api/session", None, false).await).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(session["authenticated"], false);
    assert_eq!(
        client.command("overview", json!({})).await.0,
        StatusCode::UNAUTHORIZED
    );

    let mut foreign = client.request(Method::GET, "/api/session", None, false);
    foreign
        .headers_mut()
        .insert("host", "attacker.invalid".parse().unwrap());
    assert_eq!(
        client.app.clone().oneshot(foreign).await.unwrap().status(),
        StatusCode::BAD_REQUEST
    );
    service.shutdown().await;
}

/// Manual browser fixture for the bundled UI and its real HTTP command routes.
/// Run with `cargo test -p reborn-cli --features web web::tests::manual_browser_fixture -- --ignored --nocapture`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "manual fixture; uses only local mock services"]
async fn manual_browser_fixture() {
    let temp = tempfile::tempdir().unwrap();
    let ad = AllDebridMock::start().await;
    let origin = HttpOrigin::start().await;
    let mut origin_file = FileSpec::new(2_500_000, 89);
    origin_file.throttle_bps = 300_000;
    let download = origin.add("fixture-content", origin_file);
    let hoster_link = "https://hoster.example/browser-fixture";
    ad.add_link(
        hoster_link,
        MockLink {
            filename: "browser-fixture.bin".into(),
            size: 2_500_000,
            download_urls: vec![download],
            delayed_polls: 0,
            error: None,
        },
    );
    let nntp = mock_nntp().await;
    let coord = coordinator().await;
    let (worker_id, worker_token) = coord.register_worker("web-fixture-worker");
    coord.enqueue(hoster_link);

    // Keep a completely fresh config so the browser walks through the actual
    // three-step assistant. The credentials are dummy values in memory only.
    let secrets = Arc::new(LayeredStore {
        env: EnvSecretStore,
        keyring: None,
        session: Default::default(),
    });
    secrets
        .session
        .set(names::ALLDEBRID_API_KEY, &Secret::new(MOCK_API_KEY))
        .unwrap();
    secrets
        .session
        .set(
            &names::usenet_password("destino"),
            &Secret::new(NNTP_PASSWORD),
        )
        .unwrap();
    secrets
        .session
        .set(names::COORDINATOR_TOKEN, &Secret::new(worker_token))
        .unwrap();
    let mut ctx = WorkerContext::open(
        Paths::under(temp.path()),
        WorkerConfig::default(),
        secrets.clone(),
    )
    .unwrap();
    ctx.overrides.alldebrid_base_url = Some(ad.base_url());
    ctx.overrides.policy = NetPolicy::LOCAL_TESTING;
    ctx.overrides.retry_base = Duration::from_millis(10);
    ctx.overrides.schedule_tick = Duration::from_millis(50);
    let service = Arc::new(LocalService::from_context(ctx, secrets, true).unwrap());

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let host = address.to_string();
    let password = Secret::new("fixture-browser-password");
    let auth = AuthState::new(
        Some(&password),
        false,
        false,
        [host.clone(), format!("localhost:{}", address.port())],
    )
    .unwrap();
    let app = app(Arc::clone(&service), auth);
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .unwrap();
    });

    println!("Manual browser fixture: http://{address}/");
    println!("Dummy web password: fixture-browser-password");
    println!(
        "Mock coordinator: {} (registered worker id: {worker_id})",
        coord.url
    );
    println!(
        "Mock NNTP: 127.0.0.1:{} user=user (dummy password is seeded in memory)",
        nntp.addr.port()
    );
    println!("A 2.5 MB synthetic file is queued; the local origin is rate-limited to 300 KB/s.");
    println!(
        "Open the URL, sign in, complete the setup assistant, and watch the mock transfer. Press Ctrl-C to stop."
    );
    let _ = tokio::signal::ctrl_c().await;
    service.shutdown().await;
    server.abort();
}

/// No anonymous collaborators: without a nick the coordinated worker does not
/// start (and says why), and joined local uploads are not shared.
#[tokio::test]
async fn collaborating_requires_a_nick() {
    let temp = tempfile::tempdir().unwrap();
    let alldebrid = AllDebridMock::start().await;
    let nntp = mock_nntp().await;
    let coord = coordinator().await;
    let (service, _secrets) = service(&temp, &alldebrid, &nntp).await;
    let mut config = service.get_config().await.unwrap();
    assert_eq!(config.nick, None);
    config.coordinator.url = Some(coord.url.clone());
    config.coordinator.enabled = true;
    // saving settings still works without a nick
    service
        .save_config(config.clone(), Some(true))
        .await
        .unwrap();

    service.worker_start().await.unwrap();
    let ov = serde_json::to_value(service.overview().await.unwrap()).unwrap();
    assert_eq!(ov["worker_running"], false);
    assert_eq!(ov["worker_error"], reborn_worker::service::NICK_REQUIRED);

    let file = temp.path().join("movie.mkv");
    std::fs::write(&file, b"data").unwrap();
    let job = reborn_worker::local_upload::LocalJob {
        title: "Movie".into(),
        files: vec![reborn_worker::local_upload::LocalFile {
            path: file,
            name: "Movie.mkv".into(),
            folder: vec![],
            remote: None,
            media_info: None,
        }],
        account: None,
        metadata: None,
        fresh: None,
        remote: None,
    };
    assert_eq!(
        service.upload_local(job).await.unwrap_err(),
        "nick_required"
    );
}

#[tokio::test]
async fn web_api_supports_proxy_config_and_check_network_proxy() {
    let temp = TempDir::new().unwrap();
    let alldebrid = AllDebridMock::start().await;
    let nntp = mock_nntp().await;
    let (service, _secrets) = service(&temp, &alldebrid, &nntp).await;
    let auth = AuthState::new(None, false, false, vec![HOST.into()]).unwrap();
    let mut client = Client::new(app(service, auth));
    client.bootstrap().await;

    // Invalid proxy provider is rejected cleanly.
    let (status, _) = client
        .command("check_network_proxy", json!({ "provider": "usenet" }))
        .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);

    // Embedded credentials in a saved proxy URL are rejected by validation.
    let (status, mut cfg) = client.command("get_config", json!({})).await;
    assert_eq!(status, StatusCode::OK);
    cfg["network"] = json!({
        "enabled": true,
        "alldebrid": { "enabled": true, "url": "socks5h://u:p@10.64.0.1:1080" }
    });
    let (status, _) = client
        .command("save_config", json!({ "config": cfg, "restart": false }))
        .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);

    // Valid proxy configuration saves without restart and overview reports password flags.
    cfg["network"] = json!({
        "enabled": true,
        "alldebrid": { "enabled": true, "url": "socks5h://10.64.0.1:1080", "username": "mullvad" }
    });
    let (status, _) = client
        .command("save_config", json!({ "config": cfg, "restart": false }))
        .await;
    assert_eq!(status, StatusCode::OK);
    let (status, ov) = client.command("overview", json!({})).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(ov["proxy_passwords_configured"]["alldebrid"], false);
    assert_eq!(ov["proxy_passwords_configured"]["direct"], false);
}
