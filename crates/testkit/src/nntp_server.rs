//! In-process mock NNTP server.
//!
//! Behaves like a typical posting-enabled Usenet server for the commands the
//! client uses, and lets tests inject the failure modes that matter for
//! exactly-once reasoning:
//!
//! * [`Fault::AcceptThenDrop`]: store the article, then close the connection
//!   without replying (client cannot know it was accepted).
//! * [`Fault::DropBeforeStore`]: close the connection without storing.
//! * [`Fault::Reject`]: reply with an arbitrary status (e.g. 441, 400, 502).
//! * [`Fault::AcceptButLose`]: reply 240 without storing the article.
//!
//! In [`StoreMode::VerifyOnly`] bodies are yEnc-decoded and only their CRC32,
//! offset and length are kept, so multi-GB transfers can be tested without
//! storing their content.

use std::collections::{HashMap, VecDeque};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufStream};
use tokio::net::TcpListener;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StoreMode {
    /// Keep full articles (headers + body).
    Full,
    /// Decode and keep only CRC32/offset/length of each yEnc part.
    VerifyOnly,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Fault {
    AcceptThenDrop,
    DropBeforeStore,
    Reject(u16, String),
    /// Reply 240 but never store the article (lost after acceptance).
    AcceptButLose,
}

#[derive(Debug, Clone)]
pub struct MockNntpConfig {
    pub credentials: Option<(String, String)>,
    /// 200 or 201.
    pub greeting: u16,
    pub posting_allowed: bool,
    pub advertise_capabilities: bool,
    pub store: StoreMode,
    pub max_connections: usize,
    pub tls: bool,
    /// With `tls`: support TLS 1.2 and 1.3 but no ChaCha20-Poly1305 suite.
    pub tls_without_chacha20: bool,
    /// Time the server takes to start answering each `BODY` (backend
    /// storage). Pipelined commands on one connection are served in order,
    /// so this adds up per connection like on a real server.
    pub body_delay: std::time::Duration,
    pub group_high: HashMap<String, u64>,
}

impl Default for MockNntpConfig {
    fn default() -> Self {
        Self {
            credentials: Some(("user".into(), "pass".into())),
            greeting: 200,
            posting_allowed: true,
            advertise_capabilities: true,
            store: StoreMode::Full,
            max_connections: 64,
            tls: false,
            tls_without_chacha20: false,
            body_delay: std::time::Duration::ZERO,
            group_high: HashMap::new(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct StoredArticle {
    pub headers: String,
    /// Dot-unstuffed body (Full mode only).
    pub body: Option<Vec<u8>>,
    /// Decoded part info (VerifyOnly mode, or Full mode when decodable).
    pub part_crc32: Option<u32>,
    pub part_offset: Option<u64>,
    pub part_len: Option<u64>,
}

#[derive(Default)]
pub struct State {
    pub articles: Mutex<HashMap<String, StoredArticle>>,
    /// Faults applied to the next POSTs, in order (one per POST).
    pub faults: Mutex<VecDeque<Option<Fault>>>,
    pub posts_received: AtomicU64,
    pub posts_accepted: AtomicU64,
    pub duplicates_rejected: AtomicU64,
    pub connections_total: AtomicU64,
    pub connections_active: AtomicUsize,
    pub max_concurrent_connections: AtomicUsize,
    pub bytes_received: AtomicU64,
    /// `BODY` commands answered with an article.
    pub bodies_served: AtomicU64,
    pub stat_commands: AtomicU64,
    pub group_commands: AtomicU64,
    pub quits_received: AtomicU64,
}

pub struct MockNntp {
    pub addr: SocketAddr,
    pub state: Arc<State>,
    /// PEM of the self-signed certificate (TLS mode), to trust in clients.
    pub ca_pem: Option<String>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for MockNntp {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl MockNntp {
    pub async fn start(cfg: MockNntpConfig) -> MockNntp {
        Self::start_on("127.0.0.1:0", cfg).await
    }

    /// Like [`MockNntp::start`] on a specific address (for external clients).
    pub async fn start_on(bind: &str, cfg: MockNntpConfig) -> MockNntp {
        let listener = TcpListener::bind(bind).await.expect("bind mock nntp");
        let addr = listener.local_addr().unwrap();
        let state = Arc::new(State::default());
        let (acceptor, ca_pem) = if cfg.tls {
            let ck = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
            let pem = ck.cert.pem();
            let key = rustls::pki_types::PrivateKeyDer::Pkcs8(
                rustls::pki_types::PrivatePkcs8KeyDer::from(ck.signing_key.serialize_der()),
            );
            let mut provider = rustls::crypto::ring::default_provider();
            if cfg.tls_without_chacha20 {
                provider.cipher_suites.retain(|cs| {
                    !matches!(
                        cs.suite(),
                        rustls::CipherSuite::TLS13_CHACHA20_POLY1305_SHA256
                            | rustls::CipherSuite::TLS_ECDHE_ECDSA_WITH_CHACHA20_POLY1305_SHA256
                            | rustls::CipherSuite::TLS_ECDHE_RSA_WITH_CHACHA20_POLY1305_SHA256
                    )
                });
            }
            let server = rustls::ServerConfig::builder_with_provider(Arc::new(provider))
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_no_client_auth()
                .with_single_cert(vec![ck.cert.der().clone()], key)
                .unwrap();
            (
                Some(tokio_rustls::TlsAcceptor::from(Arc::new(server))),
                Some(pem),
            )
        } else {
            (None, None)
        };
        let st = Arc::clone(&state);
        let cfg = Arc::new(cfg);
        let task = tokio::spawn(async move {
            loop {
                let Ok((sock, _)) = listener.accept().await else {
                    break;
                };
                let st = Arc::clone(&st);
                let cfg = Arc::clone(&cfg);
                let acceptor = acceptor.clone();
                tokio::spawn(async move {
                    let active = st.connections_active.fetch_add(1, Ordering::SeqCst) + 1;
                    st.connections_total.fetch_add(1, Ordering::SeqCst);
                    st.max_concurrent_connections
                        .fetch_max(active, Ordering::SeqCst);
                    match acceptor {
                        Some(acc) => {
                            if let Ok(tls) = acc.accept(sock).await {
                                let _ = session(BufStream::new(tls), &cfg, &st, active).await;
                            }
                        }
                        None => {
                            let _ = session(BufStream::new(sock), &cfg, &st, active).await;
                        }
                    }
                    st.connections_active.fetch_sub(1, Ordering::SeqCst);
                });
            }
        });
        MockNntp {
            addr,
            state,
            ca_pem,
            task,
        }
    }

    pub fn push_faults(&self, faults: impl IntoIterator<Item = Option<Fault>>) {
        self.state.faults.lock().unwrap().extend(faults);
    }

    pub fn article(&self, message_id: &str) -> Option<StoredArticle> {
        self.state.articles.lock().unwrap().get(message_id).cloned()
    }

    pub fn article_count(&self) -> usize {
        self.state.articles.lock().unwrap().len()
    }

    pub fn remove_article(&self, message_id: &str) {
        self.state.articles.lock().unwrap().remove(message_id);
    }
}

async fn session<S: AsyncRead + AsyncWrite + Unpin>(
    mut s: BufStream<S>,
    cfg: &MockNntpConfig,
    st: &State,
    active: usize,
) -> std::io::Result<()> {
    if active > cfg.max_connections {
        s.write_all(b"502 too many connections\r\n").await?;
        return s.flush().await;
    }
    s.write_all(format!("{} mock server ready\r\n", cfg.greeting).as_bytes())
        .await?;
    s.flush().await?;
    let mut authed = cfg.credentials.is_none();
    let mut pending_user: Option<String> = None;
    let mut line = String::new();
    loop {
        line.clear();
        if s.read_line(&mut line).await? == 0 {
            return Ok(());
        }
        let cmd = line.trim_end();
        let upper = cmd.to_ascii_uppercase();
        let reply: String = if upper.starts_with("AUTHINFO USER ") {
            pending_user = Some(cmd[14..].to_string());
            "381 password required".into()
        } else if upper.starts_with("AUTHINFO PASS ") {
            let pass = &cmd[14..];
            match (&cfg.credentials, &pending_user) {
                (Some((u, p)), Some(pu)) if u == pu && p == pass => {
                    authed = true;
                    "281 authentication accepted".into()
                }
                _ => "481 authentication failed".into(),
            }
        } else if upper == "CAPABILITIES" {
            if !cfg.advertise_capabilities {
                "500 unknown command".into()
            } else {
                let mut c = String::from("101 capability list\r\nVERSION 2\r\nREADER\r\n");
                if authed && cfg.posting_allowed {
                    c.push_str("POST\r\n");
                }
                if !authed {
                    c.push_str("AUTHINFO USER\r\n");
                }
                c.push('.');
                c
            }
        } else if upper == "QUIT" {
            st.quits_received.fetch_add(1, Ordering::Relaxed);
            s.write_all(b"205 bye\r\n").await?;
            s.flush().await?;
            return Ok(());
        } else if !authed {
            "480 authentication required".into()
        } else if upper == "POST" {
            if !cfg.posting_allowed {
                "440 posting not permitted".into()
            } else {
                s.write_all(b"340 send article\r\n").await?;
                s.flush().await?;
                let raw = read_dot_block(&mut s).await?;
                st.bytes_received
                    .fetch_add(raw.len() as u64, Ordering::Relaxed);
                st.posts_received.fetch_add(1, Ordering::SeqCst);
                let fault = st.faults.lock().unwrap().pop_front().flatten();
                match fault {
                    Some(Fault::DropBeforeStore) => return Ok(()),
                    Some(Fault::Reject(code, msg)) => format!("{code} {msg}"),
                    Some(Fault::AcceptButLose) => "240 article received".into(),
                    other => {
                        let reply = store(cfg, st, raw);
                        if other == Some(Fault::AcceptThenDrop) && reply.starts_with("240") {
                            return Ok(());
                        }
                        reply
                    }
                }
            }
        } else if upper.starts_with("GROUP ") {
            st.group_commands.fetch_add(1, Ordering::Relaxed);
            let group = &cmd[6..];
            match cfg.group_high.get(group) {
                Some(high) => format!("211 1 {high} {high} {group}"),
                None => "411 no such newsgroup".into(),
            }
        } else if let Some(id) = upper.strip_prefix("STAT ").map(|_| msgid_arg(cmd)) {
            st.stat_commands.fetch_add(1, Ordering::Relaxed);
            if st.articles.lock().unwrap().contains_key(&id) {
                format!("223 0 <{id}>")
            } else {
                "430 no such article".into()
            }
        } else if let Some(id) = upper.strip_prefix("BODY ").map(|_| msgid_arg(cmd)) {
            if !cfg.body_delay.is_zero() {
                tokio::time::sleep(cfg.body_delay).await;
            }
            let art = st.articles.lock().unwrap().get(&id).cloned();
            match art.and_then(|a| a.body) {
                Some(body) => {
                    st.bodies_served.fetch_add(1, Ordering::SeqCst);
                    s.write_all(format!("222 0 <{id}>\r\n").as_bytes()).await?;
                    for l in body.split_inclusive(|&b| b == b'\n') {
                        if l.first() == Some(&b'.') {
                            s.write_all(b".").await?;
                        }
                        s.write_all(l).await?;
                    }
                    ".".into()
                }
                None => "430 no such article".into(),
            }
        } else if upper.starts_with("ARTICLE ") || upper.starts_with("HEAD ") {
            let head_only = upper.starts_with("HEAD ");
            let id = msgid_arg(cmd);
            let art = st.articles.lock().unwrap().get(&id).cloned();
            match art {
                Some(a) if head_only || a.body.is_some() => {
                    let code = if head_only { 221 } else { 220 };
                    s.write_all(format!("{code} 0 <{id}>\r\n").as_bytes())
                        .await?;
                    for l in a.headers.split("\r\n") {
                        if l.starts_with('.') {
                            s.write_all(b".").await?;
                        }
                        s.write_all(l.as_bytes()).await?;
                        s.write_all(b"\r\n").await?;
                    }
                    if !head_only {
                        s.write_all(b"\r\n").await?;
                        for l in a
                            .body
                            .as_deref()
                            .unwrap_or_default()
                            .split_inclusive(|&b| b == b'\n')
                        {
                            if l.first() == Some(&b'.') {
                                s.write_all(b".").await?;
                            }
                            s.write_all(l).await?;
                        }
                    }
                    ".".into()
                }
                _ => "430 no such article".into(),
            }
        } else if upper == "DATE" {
            "111 20261129000000".into()
        } else if upper == "MODE READER" {
            "200 reader mode".into()
        } else {
            "500 unknown command".into()
        };
        s.write_all(reply.as_bytes()).await?;
        s.write_all(b"\r\n").await?;
        s.flush().await?;
    }
}

fn msgid_arg(cmd: &str) -> String {
    cmd.split_whitespace()
        .nth(1)
        .unwrap_or("")
        .trim_start_matches('<')
        .trim_end_matches('>')
        .to_string()
}

async fn read_dot_block<S: AsyncRead + AsyncWrite + Unpin>(
    s: &mut BufStream<S>,
) -> std::io::Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut l = Vec::new();
    loop {
        l.clear();
        if s.read_until(b'\n', &mut l).await? == 0 {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
        if l == b".\r\n" {
            return Ok(out);
        }
        out.extend_from_slice(if l.starts_with(b"..") { &l[1..] } else { &l });
    }
}

fn store(cfg: &MockNntpConfig, st: &State, raw: Vec<u8>) -> String {
    let Some(split) = raw.windows(4).position(|w| w == b"\r\n\r\n") else {
        return "441 no header/body separator".into();
    };
    let headers = String::from_utf8_lossy(&raw[..split]).into_owned();
    let body = raw[split + 4..].to_vec();
    let Some(id) = headers
        .lines()
        .find_map(|h| h.strip_prefix("Message-ID: "))
        .map(|v| {
            v.trim()
                .trim_start_matches('<')
                .trim_end_matches('>')
                .to_string()
        })
    else {
        return "441 missing Message-ID".into();
    };
    for required in ["From: ", "Newsgroups: ", "Subject: "] {
        if !headers.lines().any(|h| h.starts_with(required)) {
            return format!("441 missing {}", required.trim_end_matches(": "));
        }
    }
    let decoded = reborn_yenc::decode_part(&body);
    let (crc, off, len) = match &decoded {
        Ok(d) => (
            Some(crc32fast::hash(&d.data)),
            Some(d.offset),
            Some(d.data.len() as u64),
        ),
        Err(_) => (None, None, None),
    };
    if cfg.store == StoreMode::VerifyOnly && decoded.is_err() {
        return "441 body is not valid yEnc".into();
    }
    let mut arts = st.articles.lock().unwrap();
    if arts.contains_key(&id) {
        st.duplicates_rejected.fetch_add(1, Ordering::SeqCst);
        return "441 435 duplicate message-id".into();
    }
    arts.insert(
        id,
        StoredArticle {
            headers: if cfg.store == StoreMode::Full {
                headers
            } else {
                String::new()
            },
            body: (cfg.store == StoreMode::Full).then_some(body),
            part_crc32: crc,
            part_offset: off,
            part_len: len,
        },
    );
    st.posts_accepted.fetch_add(1, Ordering::SeqCst);
    "240 article received".into()
}
