//! End-to-end tests for optional per-provider HTTP/SOCKS5 proxies:
//! - AllDebrid traffic routes through explicit SOCKS5 when enabled
//! - Toggling proxy on/off applies live without restarting the worker or app
//! - Per-provider independence (AllDebrid proxied while direct remains unproxied)
//! - Fail-closed leak protection when the proxy/VPN tunnel drops
//! - Connectivity + public IP probe (`check_network_proxy`)

use reborn_core::Secret;
use reborn_providers::net_guard::NetPolicy;
use reborn_testkit::alldebrid_mock::{AllDebridMock, MOCK_API_KEY};
use reborn_worker::config::{NetworkSettings, ProviderProxy, ProxyProvider};
use reborn_worker::secrets::{EnvSecretStore, LayeredStore, SecretStore, names};
use reborn_worker::service::LocalService;
use reborn_worker::{Paths, WorkerConfig, WorkerContext};
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

async fn start_mock_socks5() -> (SocketAddr, Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_c = Arc::clone(&hits);
    let task = tokio::spawn(async move {
        while let Ok((mut client, _)) = listener.accept().await {
            let hits_c = Arc::clone(&hits_c);
            tokio::spawn(async move {
                let mut hdr = [0u8; 2];
                if client.read_exact(&mut hdr).await.is_err() || hdr[0] != 5 {
                    return;
                }
                let mut methods = vec![0u8; hdr[1] as usize];
                if client.read_exact(&mut methods).await.is_err() {
                    return;
                }
                if client.write_all(&[5, 0]).await.is_err() {
                    return;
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
                        format!(
                            "{}:{}",
                            String::from_utf8_lossy(&dom),
                            u16::from_be_bytes(port)
                        )
                    }
                    _ => return,
                };
                let Ok(mut upstream) = tokio::net::TcpStream::connect(&dest).await else {
                    let _ = client.write_all(&[5, 4, 0, 1, 0, 0, 0, 0, 0, 0]).await;
                    return;
                };
                hits_c.fetch_add(1, Ordering::SeqCst);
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

async fn start_mock_ip_echo(payload: &'static str) -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        while let Ok((mut s, _)) = listener.accept().await {
            let mut buf = [0u8; 2048];
            let _ = s.read(&mut buf).await;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                payload.len(),
                payload
            );
            let _ = s.write_all(resp.as_bytes()).await;
        }
    });
    (format!("http://127.0.0.1:{}/json", addr.port()), task)
}

#[tokio::test]
async fn alldebrid_proxy_toggles_live_and_fails_closed_without_affecting_other_providers() {
    let alldebrid = AllDebridMock::start().await;
    let (socks_addr, socks_hits, socks_task) = start_mock_socks5().await;
    let (ip_url, ip_task) = start_mock_ip_echo(
        r#"{"ip":"185.213.154.68","mullvad_exit_ip":true,"country":"Spain","city":"Madrid"}"#,
    )
    .await;

    let tmp = tempfile::tempdir().unwrap();
    let secrets = Arc::new(LayeredStore {
        env: EnvSecretStore,
        keyring: None,
        session: Default::default(),
    });
    secrets
        .session
        .set(names::ALLDEBRID_API_KEY, &Secret::new(MOCK_API_KEY))
        .unwrap();

    let mut ctx = WorkerContext::open(
        Paths::under(tmp.path()),
        WorkerConfig::default(),
        secrets.clone(),
    )
    .unwrap();
    ctx.overrides.policy = NetPolicy::LOCAL_TESTING;
    ctx.overrides.alldebrid_base_url = Some(format!("http://{}", alldebrid.addr));
    ctx.overrides.ip_check_url = Some(ip_url.clone());
    // Hold a clone of the initial context to verify in-place live propagation
    // (simulating an already-running coordinator loop that was not restarted).
    let live_network_handle = Arc::clone(&ctx.network);
    let service = LocalService::from_context(ctx, secrets, false).unwrap();

    // 1. Disabled by default: AllDebrid connects directly without touching SOCKS5.
    let acc = service.check_alldebrid().await.unwrap();
    assert_eq!(acc["premium"], true);
    assert_eq!(socks_hits.load(Ordering::SeqCst), 0);

    // 2. Enable SOCKS5 proxy for AllDebrid ONLY, with restart = false.
    let mut cfg = service.get_config().await.unwrap();
    cfg.network = NetworkSettings {
        enabled: true,
        alldebrid: ProviderProxy {
            enabled: true,
            url: Some(format!("socks5h://127.0.0.1:{}", socks_addr.port())),
            username: None,
        },
        direct: ProviderProxy::default(),
    };
    service.save_config(cfg.clone(), Some(false)).await.unwrap();
    assert!(
        live_network_handle.read().unwrap().enabled,
        "shared live NetworkSettings must update in place without restart"
    );

    let acc = service.check_alldebrid().await.unwrap();
    assert_eq!(acc["premium"], true);
    let hits_after_enable = socks_hits.load(Ordering::SeqCst);
    assert!(
        hits_after_enable >= 1,
        "AllDebrid must route through the configured SOCKS5 proxy"
    );

    // 3. Connectivity + public IP probe confirms Mullvad metadata via proxy,
    // while `direct` remains independent (unproxied).
    let ad_probe = service
        .check_network_proxy("alldebrid".into())
        .await
        .unwrap();
    assert_eq!(ad_probe.provider, ProxyProvider::Alldebrid);
    assert!(ad_probe.via_proxy);
    assert_eq!(ad_probe.public_ip, "185.213.154.68");
    assert_eq!(ad_probe.mullvad_exit_ip, Some(true));
    assert_eq!(ad_probe.country.as_deref(), Some("Spain"));
    assert_eq!(ad_probe.city.as_deref(), Some("Madrid"));
    assert!(socks_hits.load(Ordering::SeqCst) > hits_after_enable);

    let hits_before_direct = socks_hits.load(Ordering::SeqCst);
    let direct_probe = service.check_network_proxy("direct".into()).await.unwrap();
    assert_eq!(direct_probe.provider, ProxyProvider::Direct);
    assert!(!direct_probe.via_proxy);
    assert_eq!(direct_probe.proxy_url, None);
    assert_eq!(
        socks_hits.load(Ordering::SeqCst),
        hits_before_direct,
        "direct provider must stay independent and bypass AllDebrid's proxy"
    );

    // 4. Fail-closed leak protection: simulate WireGuard/SOCKS5 dropping.
    let dead_port = {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        l.local_addr().unwrap().port()
    };
    cfg.network.alldebrid.url = Some(format!("socks5h://127.0.0.1:{dead_port}"));
    service.save_config(cfg.clone(), Some(false)).await.unwrap();

    assert!(
        service.check_alldebrid().await.is_err(),
        "AllDebrid must fail closed when its proxy/VPN tunnel is down"
    );
    assert!(
        service
            .check_network_proxy("alldebrid".into())
            .await
            .is_err(),
        "proxy probe must fail closed when the tunnel is down"
    );
    // Direct provider still works unaffected.
    assert!(service.check_network_proxy("direct".into()).await.is_ok());

    // 5. Disable master toggle live without restart: AllDebrid works directly again.
    cfg.network.enabled = false;
    service.save_config(cfg, Some(false)).await.unwrap();
    assert!(!live_network_handle.read().unwrap().enabled);
    let acc = service.check_alldebrid().await.unwrap();
    assert_eq!(acc["premium"], true);

    socks_task.abort();
    ip_task.abort();
}
