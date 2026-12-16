//! AllDebrid (API v4) source provider.
//!
//! Based on the official documentation at <https://docs.alldebrid.com/>
//! (checked 2026-11-29). Summary of what is used:
//!
//! | purpose            | endpoint                    | notes                                   |
//! |--------------------|-----------------------------|-----------------------------------------|
//! | validate key       | `GET /v4/user`              | premium flags, `premiumUntil`           |
//! | link metadata      | `POST /v4/link/infos`       | `link[]`, per-link `error`              |
//! | redirectors        | `POST /v4/link/redirector`  | expands to hoster links                 |
//! | download URL       | `POST /v4/link/unlock`      | may return `delayed` id                 |
//! | delayed generation | `POST /v4/link/delayed`     | poll ≥ 5 s; status 1/2/3                |
//! | magnets            | `POST /v4/magnet/upload`    | `magnets[]`, `ready`, `id`, `hash`      |
//! | magnet status      | `POST /v4.1/magnet/status`  | `statusCode` 0–3 busy, 4 ready, ≥5 err  |
//! | magnet files       | `POST /v4/magnet/files`     | tree of `{n, s, l}` / `{n, e}`          |
//!
//! * Auth: `Authorization: Bearer <apikey>` (never in the URL).
//! * Published limits: 12 req/s and 600 req/min (excess → 429/503). The
//!   client stays below them with a local limiter and honours Retry-After.
//! * Every response is `{status, data | error{code,message}}`; anything else
//!   (non-JSON, missing `status`) is treated as a failure.
//! * HTTP Range support of download servers is not documented: it is
//!   detected per response (`Accept-Ranges` / `206`).
//!
//! Nothing here tries to work around account limits, bans or restrictions:
//! those errors stop the worker and are shown to the user.

use async_trait::async_trait;
use reborn_core::Secret;
use reborn_providers::http::{HttpByteSource, retry_after_secs};
use reborn_providers::net_guard::{NetPolicy, ProxyConfig, guarded_bulk_client_with_proxy};
use reborn_providers::{
    ByteSource, OpenedStream, ResolvedLink, SourceError, SourceFile, SourceProvider,
};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// How long an unlocked download URL stays cached in memory between `resolve`
/// and `open_file`. Expired URLs are refreshed transparently on 404/410.
const UNLOCK_CACHE_TTL: Duration = Duration::from_secs(8 * 60);
const UNLOCK_CACHE_MAX: usize = 64;

// JDownloader's AllDebrid plugin sends "JDownloader " followed by its SVN revision.
const ALLDEBRID_USER_AGENT: &str = "JDownloader 49866";

pub const DEFAULT_BASE_URL: &str = "https://api.alldebrid.com";

mod normalize;
pub use normalize::{LinkKind, classify_link, normalize_link};

#[derive(Debug, Clone)]
pub struct AllDebridConfig {
    pub api_key: Secret,
    /// Overridable for tests only; production uses [`DEFAULT_BASE_URL`].
    pub base_url: String,
    pub policy: NetPolicy,
    /// Optional explicit outbound proxy (e.g. Mullvad SOCKS5 or HTTP/HTTPS).
    pub proxy: Option<ProxyConfig>,
    /// How long to wait for delayed links / magnets to become ready.
    pub max_delayed_wait: Duration,
    pub delayed_poll_interval: Duration,
}

impl AllDebridConfig {
    pub fn new(api_key: Secret) -> Self {
        Self {
            api_key,
            base_url: DEFAULT_BASE_URL.into(),
            policy: NetPolicy::STRICT,
            proxy: None,
            max_delayed_wait: Duration::from_secs(600),
            delayed_poll_interval: Duration::from_secs(5),
        }
    }
}

/// Local request limiter: at most 10 req/s and 500 req/min (below the
/// published 12/s and 600/min).
struct ApiLimiter {
    sent: Mutex<VecDeque<Instant>>,
}

impl ApiLimiter {
    const PER_SEC: usize = 10;
    const PER_MIN: usize = 500;

    async fn wait(&self) {
        loop {
            let delay = {
                let mut q = self.sent.lock().unwrap();
                let now = Instant::now();
                while q
                    .front()
                    .is_some_and(|t| now.duration_since(*t) > Duration::from_secs(60))
                {
                    q.pop_front();
                }
                let last_sec = q
                    .iter()
                    .filter(|t| now.duration_since(**t) < Duration::from_secs(1))
                    .count();
                if q.len() < Self::PER_MIN && last_sec < Self::PER_SEC {
                    q.push_back(now);
                    None
                } else if q.len() >= Self::PER_MIN {
                    Some(
                        Duration::from_secs(60)
                            .saturating_sub(now.duration_since(*q.front().unwrap())),
                    )
                } else {
                    Some(Duration::from_millis(100))
                }
            };
            match delay {
                None => return,
                Some(d) => tokio::time::sleep(d.max(Duration::from_millis(10))).await,
            }
        }
    }
}

pub struct AllDebridClient {
    http: reqwest::Client,
    cfg: AllDebridConfig,
    limiter: ApiLimiter,
}

#[derive(Deserialize)]
struct Envelope<T> {
    status: String,
    data: Option<T>,
    error: Option<ApiError>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ApiError {
    pub code: String,
    #[serde(default)]
    pub message: String,
}

/// Accepts JSON numbers or numeric strings (the docs' examples mix both).
fn de_u64_lenient<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<u64>, D::Error> {
    let v: Option<serde_json::Value> = Option::deserialize(d)?;
    Ok(match v {
        Some(serde_json::Value::Number(n)) => n.as_u64(),
        Some(serde_json::Value::String(s)) => s.parse().ok(),
        _ => None,
    })
}

fn de_string_lenient<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    let v: Option<serde_json::Value> = Option::deserialize(d)?;
    Ok(match v {
        Some(serde_json::Value::String(s)) => Some(s),
        Some(serde_json::Value::Number(n)) => Some(n.to_string()),
        _ => None,
    })
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountInfo {
    pub username: String,
    #[serde(default)]
    pub is_premium: bool,
    #[serde(default)]
    pub is_subscribed: bool,
    #[serde(default)]
    pub is_trial: bool,
    #[serde(default, deserialize_with = "de_u64_lenient")]
    pub premium_until: Option<u64>,
}

#[derive(Deserialize)]
struct UserData {
    user: AccountInfo,
}

#[derive(Debug, Clone, Deserialize)]
pub struct LinkInfo {
    pub link: String,
    pub filename: Option<String>,
    #[serde(default, deserialize_with = "de_u64_lenient")]
    pub size: Option<u64>,
    pub host: Option<String>,
    pub error: Option<ApiError>,
}

#[derive(Deserialize)]
struct InfosData {
    infos: Vec<LinkInfo>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Unlocked {
    #[serde(default)]
    pub link: Option<String>,
    pub filename: Option<String>,
    #[serde(default, deserialize_with = "de_u64_lenient")]
    pub filesize: Option<u64>,
    #[serde(default, deserialize_with = "de_string_lenient")]
    pub id: Option<String>,
    #[serde(default, deserialize_with = "de_string_lenient")]
    pub delayed: Option<String>,
}

#[derive(Deserialize)]
struct DelayedData {
    status: u8,
    #[serde(default)]
    link: Option<String>,
}

#[derive(Deserialize)]
struct RedirectorData {
    links: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct MagnetUploaded {
    #[serde(default)]
    pub hash: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default, deserialize_with = "de_u64_lenient")]
    pub size: Option<u64>,
    #[serde(default)]
    pub ready: bool,
    #[serde(default, deserialize_with = "de_u64_lenient")]
    pub id: Option<u64>,
    pub error: Option<ApiError>,
}

#[derive(Deserialize)]
struct MagnetUploadData {
    magnets: Vec<MagnetUploaded>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MagnetStatus {
    #[serde(default, deserialize_with = "de_u64_lenient")]
    pub id: Option<u64>,
    pub filename: Option<String>,
    #[serde(default, deserialize_with = "de_u64_lenient")]
    pub size: Option<u64>,
    #[serde(default)]
    pub status: Option<String>,
    pub status_code: u32,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum MagnetsField {
    List(Vec<MagnetStatus>),
    One(MagnetStatus),
}

#[derive(Deserialize)]
struct MagnetStatusData {
    magnets: MagnetsField,
}

/// Node of the `magnet/files` tree: file `{n, s, l}` or folder `{n, e}`.
#[derive(Debug, Clone, Deserialize)]
pub struct FileNode {
    pub n: String,
    #[serde(default, deserialize_with = "de_u64_lenient")]
    pub s: Option<u64>,
    #[serde(default)]
    pub l: Option<String>,
    #[serde(default)]
    pub e: Option<Vec<FileNode>>,
}

#[derive(Deserialize)]
struct MagnetFilesItem {
    #[serde(default)]
    files: Option<Vec<FileNode>>,
    error: Option<ApiError>,
}

#[derive(Deserialize)]
struct MagnetFilesData {
    magnets: Vec<MagnetFilesItem>,
}

/// Maps documented AllDebrid error codes to provider-neutral errors.
pub fn map_error(e: &ApiError) -> SourceError {
    let msg = format!("{} ({})", e.code, reborn_core::redact(&e.message));
    match e.code.as_str() {
        "AUTH_MISSING_APIKEY" | "AUTH_BAD_APIKEY" | "AUTH_USER_BANNED" => SourceError::Auth(msg),
        "AUTH_BLOCKED" => SourceError::AccountRestricted(format!(
            "{msg}: AllDebrid blocked this location/IP. Confirm it from the AllDebrid e-mail or website"
        )),
        "MUST_BE_PREMIUM"
        | "FREE_TRIAL_LIMIT_REACHED"
        | "MAGNET_MUST_BE_PREMIUM"
        | "NO_SERVER"
        | "MAGNET_NO_SERVER" => SourceError::AccountRestricted(msg),
        "MAINTENANCE"
        | "LINK_HOST_UNAVAILABLE"
        | "LINK_TEMPORARY_UNAVAILABLE"
        | "LINK_HOST_FULL"
        | "LINK_TOO_MANY_DOWNLOADS"
        | "LINK_HOST_LIMIT_REACHED"
        | "MAGNET_TOO_MANY_ACTIVE"
        | "MAGNET_PROCESSING" => SourceError::Temporary(msg),
        "LINK_DOWN"
        | "LINK_ERROR"
        | "MAGNET_INVALID_ID"
        | "DELAYED_INVALID_ID"
        | "STREAM_INVALID_GEN_ID" => SourceError::Unavailable(msg),
        "LINK_HOST_NOT_SUPPORTED"
        | "LINK_NOT_SUPPORTED"
        | "BAD_LINK"
        | "LINK_IS_MISSING"
        | "LINK_PASS_PROTECTED"
        | "MAGNET_INVALID_URI"
        | "MAGNET_NO_URI"
        | "REDIRECTOR_NOT_SUPPORTED"
        | "REDIRECTOR_ERROR" => SourceError::Unsupported(msg),
        _ => SourceError::Unexpected(msg),
    }
}

/// `link/infos` errors that `link/unlock` may contradict: AllDebrid's infos
/// check reports some live links as down, so these are confirmed by unlocking.
fn is_infos_only_down(e: &ApiError) -> bool {
    matches!(e.code.as_str(), "LINK_DOWN")
}

impl AllDebridClient {
    pub fn new(cfg: AllDebridConfig) -> Result<Self, SourceError> {
        if cfg.api_key.is_empty()
            || cfg
                .api_key
                .expose()
                .chars()
                .any(|c| c.is_control() || c.is_whitespace())
        {
            return Err(SourceError::Auth("API key is empty or malformed".into()));
        }
        let base = url::Url::parse(&cfg.base_url)
            .map_err(|_| SourceError::Unexpected("invalid base URL".into()))?;
        reborn_providers::net_guard::check_url(&base, cfg.policy)
            .map_err(|e| SourceError::Blocked(e.to_string()))?;
        // The same client downloads the unlocked files.
        let http =
            guarded_bulk_client_with_proxy(cfg.policy, ALLDEBRID_USER_AGENT, cfg.proxy.as_ref())
                .map_err(|e| SourceError::Unexpected(reborn_core::redact(&e.to_string())))?;
        Ok(Self {
            http,
            cfg,
            limiter: ApiLimiter {
                sent: Mutex::new(VecDeque::new()),
            },
        })
    }

    async fn call<T: DeserializeOwned>(
        &self,
        get: bool,
        path: &str,
        params: &[(&str, &str)],
    ) -> Result<T, SourceError> {
        self.limiter.wait().await;
        let url = format!("{}{}", self.cfg.base_url.trim_end_matches('/'), path);
        let auth = format!("Bearer {}", self.cfg.api_key.expose());
        let req = if get {
            self.http.get(&url)
        } else {
            let mut ser = url::form_urlencoded::Serializer::new(String::new());
            for (k, v) in params {
                ser.append_pair(k, v);
            }
            self.http
                .post(&url)
                .header(
                    reqwest::header::CONTENT_TYPE,
                    "application/x-www-form-urlencoded",
                )
                .body(ser.finish())
        };
        let resp = req
            .header(reqwest::header::AUTHORIZATION, auth)
            .send()
            .await
            .map_err(|e| SourceError::Network(reborn_core::redact(&e.without_url().to_string())))?;
        let status = resp.status();
        if status.as_u16() == 429 || status.as_u16() == 503 {
            return Err(SourceError::RateLimited {
                retry_after_secs: retry_after_secs(resp.headers()),
            });
        }
        if status.is_server_error() {
            return Err(SourceError::Temporary(format!(
                "AllDebrid HTTP {}",
                status.as_u16()
            )));
        }
        let body = resp
            .bytes()
            .await
            .map_err(|e| SourceError::Network(e.without_url().to_string()))?;
        if body.len() > 8 * 1024 * 1024 {
            return Err(SourceError::Unexpected("response too large".into()));
        }
        let env: Envelope<T> = serde_json::from_slice(&body).map_err(|e| {
            SourceError::Unexpected(format!(
                "invalid API response (HTTP {}): {e}",
                status.as_u16()
            ))
        })?;
        match (env.status.as_str(), env.data, env.error) {
            ("success", Some(d), _) => Ok(d),
            (_, _, Some(e)) => Err(map_error(&e)),
            _ => Err(SourceError::Unexpected(format!(
                "API status '{}' without data",
                env.status
            ))),
        }
    }

    /// Validates the API key and returns account information.
    pub async fn account(&self) -> Result<AccountInfo, SourceError> {
        Ok(self.call::<UserData>(true, "/v4/user", &[]).await?.user)
    }

    pub async fn link_infos(&self, links: &[&str]) -> Result<Vec<LinkInfo>, SourceError> {
        let params: Vec<(&str, &str)> = links.iter().map(|l| ("link[]", *l)).collect();
        Ok(self
            .call::<InfosData>(false, "/v4/link/infos", &params)
            .await?
            .infos)
    }

    pub async fn redirector(&self, link: &str) -> Result<Vec<String>, SourceError> {
        Ok(self
            .call::<RedirectorData>(false, "/v4/link/redirector", &[("link", link)])
            .await?
            .links)
    }

    pub async fn unlock(&self, link: &str) -> Result<Unlocked, SourceError> {
        self.call(false, "/v4/link/unlock", &[("link", link)]).await
    }

    /// Unlocks and, if generation is delayed, polls until the URL is ready.
    pub async fn download_url(&self, link: &str) -> Result<(Secret, Unlocked), SourceError> {
        let u = self.unlock(link).await?;
        if let Some(l) = u.link.clone().filter(|l| !l.is_empty()) {
            return Ok((Secret::new(l), u));
        }
        let delayed = u
            .delayed
            .clone()
            .ok_or_else(|| SourceError::Unexpected("unlock without link or delayed id".into()))?;
        let url = self.poll_delayed(&delayed).await?;
        Ok((url, u))
    }

    /// Polls a previously returned `/v4/link/unlock` delayed id until ready.
    pub async fn poll_delayed(&self, delayed: &str) -> Result<Secret, SourceError> {
        let deadline = Instant::now() + self.cfg.max_delayed_wait;
        loop {
            tokio::time::sleep(self.cfg.delayed_poll_interval).await;
            let d: DelayedData = self
                .call(false, "/v4/link/delayed", &[("id", delayed)])
                .await?;
            match d.status {
                2 => {
                    let l = d.link.filter(|l| !l.is_empty()).ok_or_else(|| {
                        SourceError::Unexpected("delayed ready without link".into())
                    })?;
                    return Ok(Secret::new(l));
                }
                3 => {
                    return Err(SourceError::Unavailable(
                        "AllDebrid could not generate the link".into(),
                    ));
                }
                _ if Instant::now() > deadline => {
                    return Err(SourceError::Temporary(
                        "delayed link not ready in time".into(),
                    ));
                }
                _ => {}
            }
        }
    }

    pub async fn magnet_upload(&self, magnet: &str) -> Result<MagnetUploaded, SourceError> {
        let d: MagnetUploadData = self
            .call(false, "/v4/magnet/upload", &[("magnets[]", magnet)])
            .await?;
        let m = d
            .magnets
            .into_iter()
            .next()
            .ok_or_else(|| SourceError::Unexpected("empty magnet upload".into()))?;
        if let Some(e) = &m.error {
            return Err(map_error(e));
        }
        Ok(m)
    }

    pub async fn magnet_status(&self, id: u64) -> Result<MagnetStatus, SourceError> {
        let id = id.to_string();
        let d: MagnetStatusData = self
            .call(false, "/v4.1/magnet/status", &[("id", id.as_str())])
            .await?;
        match d.magnets {
            MagnetsField::One(m) => Ok(m),
            MagnetsField::List(v) => v
                .into_iter()
                .next()
                .ok_or_else(|| SourceError::Unavailable("magnet not found".into())),
        }
    }

    pub async fn magnet_files(&self, id: u64) -> Result<Vec<FileNode>, SourceError> {
        let id = id.to_string();
        let d: MagnetFilesData = self
            .call(false, "/v4/magnet/files", &[("id[]", id.as_str())])
            .await?;
        let m = d
            .magnets
            .into_iter()
            .next()
            .ok_or_else(|| SourceError::Unexpected("empty magnet files".into()))?;
        if let Some(e) = &m.error {
            return Err(map_error(e));
        }
        Ok(m.files.unwrap_or_default())
    }
}

/// True when AllDebrid gave no usable file name: empty, or its own
/// advertising text (seen for real: "alldebrid.com for a fast premium link
/// generator").
pub fn is_placeholder_name(name: &str) -> bool {
    let n = name.trim();
    n.is_empty() || n.to_ascii_lowercase().contains("alldebrid")
}

/// Flattens the magnet file tree into (folders, name, size, link).
pub fn flatten_tree(nodes: &[FileNode]) -> Vec<(Vec<String>, String, Option<u64>, String)> {
    fn walk(
        nodes: &[FileNode],
        path: &mut Vec<String>,
        out: &mut Vec<(Vec<String>, String, Option<u64>, String)>,
        depth: usize,
    ) {
        if depth > 64 {
            return;
        }
        for n in nodes {
            match (&n.e, &n.l) {
                (Some(children), _) => {
                    path.push(n.n.clone());
                    walk(children, path, out, depth + 1);
                    path.pop();
                }
                (None, Some(link)) => out.push((path.clone(), n.n.clone(), n.s, link.clone())),
                (None, None) => {}
            }
        }
    }
    let mut out = Vec::new();
    walk(nodes, &mut Vec::new(), &mut out, 0);
    out
}

#[derive(Clone)]
enum CachedUnlock {
    Ready(Secret),
    Delayed(String),
}

#[derive(Clone)]
pub struct AllDebridProvider {
    client: Arc<AllDebridClient>,
    /// Short-lived cache of download URLs / delayed ids obtained during
    /// `resolve`, so `open_file` reuses them without a second `link/unlock`.
    unlocked_cache: Arc<Mutex<HashMap<String, (CachedUnlock, Instant)>>>,
}

impl AllDebridProvider {
    pub fn new(cfg: AllDebridConfig) -> Result<Self, SourceError> {
        Ok(Self {
            client: Arc::new(AllDebridClient::new(cfg)?),
            unlocked_cache: Arc::new(Mutex::new(HashMap::new())),
        })
    }

    fn cache_unlock(&self, hoster_link: &str, u: &Unlocked) {
        let entry = if let Some(l) = u.link.as_deref().filter(|l| !l.is_empty()) {
            CachedUnlock::Ready(Secret::new(l))
        } else if let Some(d) = u.delayed.as_deref().filter(|d| !d.is_empty()) {
            CachedUnlock::Delayed(d.to_string())
        } else {
            return;
        };
        let now = Instant::now();
        let mut cache = self.unlocked_cache.lock().unwrap();
        cache.retain(|_, (_, at)| now.duration_since(*at) < UNLOCK_CACHE_TTL);
        if cache.len() >= UNLOCK_CACHE_MAX
            && let Some(oldest) = cache
                .iter()
                .min_by_key(|(_, (_, at))| *at)
                .map(|(k, _)| k.clone())
        {
            cache.remove(&oldest);
        }
        cache.insert(hoster_link.to_string(), (entry, now));
    }

    fn take_cached_unlock(&self, hoster_link: &str) -> Option<CachedUnlock> {
        let now = Instant::now();
        let mut cache = self.unlocked_cache.lock().unwrap();
        cache
            .remove(hoster_link)
            .filter(|(_, at)| now.duration_since(*at) < UNLOCK_CACHE_TTL)
            .map(|(u, _)| u)
    }

    pub fn client(&self) -> &AllDebridClient {
        &self.client
    }

    async fn resolve_magnet(
        &self,
        magnet: &str,
        normalized: String,
    ) -> Result<ResolvedLink, SourceError> {
        let up = self.client.magnet_upload(magnet).await?;
        let id = up
            .id
            .ok_or_else(|| SourceError::Unexpected("magnet upload without id".into()))?;
        if !up.ready {
            let st = self.client.magnet_status(id).await?;
            match st.status_code {
                4 => {}
                0..=3 => {
                    return Err(SourceError::Temporary(format!(
                        "AllDebrid is still preparing this magnet ({})",
                        st.status.unwrap_or_default()
                    )));
                }
                c => return Err(SourceError::Unavailable(format!("magnet error status {c}"))),
            }
        }
        let files = flatten_tree(&self.client.magnet_files(id).await?)
            .into_iter()
            .map(|(path, name, size, link)| SourceFile {
                name,
                path,
                size,
                source_file_id: Some(link),
            })
            .collect::<Vec<_>>();
        if files.is_empty() {
            return Err(SourceError::Unavailable(
                "magnet has no downloadable files".into(),
            ));
        }
        Ok(ResolvedLink {
            provider: "alldebrid".into(),
            normalized_link: normalized,
            // Torrent info-hash: identifies the torrent, NOT any file's bytes.
            source_id: up.hash.map(|h| format!("btih:{}", h.to_ascii_lowercase())),
            files,
        })
    }

    async fn resolve_hoster(
        &self,
        link: &str,
        normalized: String,
    ) -> Result<ResolvedLink, SourceError> {
        // Call `link/unlock` directly for single-file hoster links: it returns
        // filename, filesize and the download URL in a single round-trip (and
        // avoids `link/infos` false `LINK_DOWN`, placeholder names and stale
        // sizes). Folder/redirector links return `Unsupported` and fall back
        // to `link/redirector` + batched `link/infos`.
        match self.client.unlock(link).await {
            Ok(u) => {
                self.cache_unlock(link, &u);
                let mut name = u.filename.filter(|n| !is_placeholder_name(n));
                let mut size = u.filesize;
                if (name.is_none() || size.is_none())
                    && let Some(url) = u.link.as_deref().filter(|l| !l.is_empty())
                {
                    let (probed_name, probed_size) =
                        self.meta_from_download_url(Secret::new(url)).await;
                    if name.is_none() {
                        name = probed_name;
                    }
                    if size.is_none() {
                        size = probed_size;
                    }
                }
                Ok(ResolvedLink {
                    provider: "alldebrid".into(),
                    normalized_link: normalized,
                    source_id: None,
                    files: vec![SourceFile {
                        name: name.unwrap_or_else(|| "file".into()),
                        path: vec![],
                        size,
                        source_file_id: Some(link.to_string()),
                    }],
                })
            }
            Err(SourceError::Unsupported(orig)) => {
                // Maybe a redirector / folder link: expand it and batch-fetch
                // metadata with `link/infos`.
                let expanded = match self.client.redirector(link).await {
                    Ok(v) => v,
                    Err(err) if err.is_transient() || err.is_account_problem() => return Err(err),
                    Err(_) => return Err(SourceError::Unsupported(orig)),
                };
                if expanded.is_empty() {
                    return Err(SourceError::Unsupported(orig));
                }
                let mut links = Vec::with_capacity(expanded.len());
                let refs: Vec<&str> = expanded.iter().map(String::as_str).collect();
                for i in self.client.link_infos(&refs).await? {
                    match &i.error {
                        None => links.push(i),
                        Some(e) if is_infos_only_down(e) => {
                            links.push(self.confirm_by_unlock(i).await?)
                        }
                        Some(e) => return Err(map_error(e)),
                    }
                }
                let mut files = Vec::with_capacity(links.len());
                for i in links {
                    let mut name = i.filename.filter(|n| !is_placeholder_name(n));
                    let mut size = i.size;
                    if name.is_none() {
                        // Only unlock eagerly in folder expansion when the name
                        // is missing/placeholder; missing sizes fall back lazily
                        // to `server_size()` right before each file transfers.
                        let (probed_name, probed_size) = self.real_meta(&i.link).await;
                        name = probed_name;
                        if size.is_none() {
                            size = probed_size;
                        }
                    }
                    files.push(SourceFile {
                        name: name.unwrap_or_else(|| "file".into()),
                        path: vec![],
                        size,
                        source_file_id: Some(i.link),
                    });
                }
                Ok(ResolvedLink {
                    provider: "alldebrid".into(),
                    normalized_link: normalized,
                    source_id: None,
                    files,
                })
            }
            Err(e) => Err(e),
        }
    }

    /// `link/infos` said the link is down: ask `link/unlock`, which is what
    /// actually downloads and often still works. On success the unlock's name,
    /// size and URL are retained; otherwise the unlock error stands.
    async fn confirm_by_unlock(&self, info: LinkInfo) -> Result<LinkInfo, SourceError> {
        match self.client.unlock(&info.link).await {
            Ok(u) => {
                self.cache_unlock(&info.link, &u);
                Ok(LinkInfo {
                    filename: u.filename,
                    size: u.filesize,
                    error: None,
                    ..info
                })
            }
            Err(e) => Err(e),
        }
    }

    /// Real file name and size when `link/infos` gave none or a placeholder:
    /// the `link/unlock` response first (caching the download URL), then the
    /// download server's `Content-Disposition`, URL path, and `Content-Length`.
    /// Only headers are read.
    async fn real_meta(&self, hoster_link: &str) -> (Option<String>, Option<u64>) {
        let Ok((url, unlocked)) = self.client.download_url(hoster_link).await else {
            return (None, None);
        };
        self.cache_unlock(hoster_link, &unlocked);
        let mut name = unlocked.filename.filter(|n| !is_placeholder_name(n));
        let mut size = unlocked.filesize;
        if name.is_some() && size.is_some() {
            return (name, size);
        }
        let (probed_name, probed_size) = self.meta_from_download_url(url).await;
        if name.is_none() {
            name = probed_name;
        }
        if size.is_none() {
            size = probed_size;
        }
        (name, size)
    }

    async fn meta_from_download_url(&self, url: Secret) -> (Option<String>, Option<u64>) {
        let src =
            HttpByteSource::with_client(self.client.http.clone(), url, self.client.cfg.policy);
        let mut name = None;
        let mut size = None;
        if let Ok(opened) = src.open(0).await {
            let hints = opened.name_hints;
            name = [hints.content_disposition, hints.url_path]
                .into_iter()
                .flatten()
                .find(|n| !is_placeholder_name(n));
            size = opened.validators.size;
        }
        (name, size)
    }
}

#[async_trait]
impl SourceProvider for AllDebridProvider {
    fn name(&self) -> &'static str {
        "alldebrid"
    }

    fn supports(&self, link: &str) -> bool {
        classify_link(link).is_some()
    }

    async fn resolve(&self, link: &str) -> Result<ResolvedLink, SourceError> {
        let kind = classify_link(link)
            .ok_or_else(|| SourceError::Unsupported("not a link or magnet".into()))?;
        let normalized =
            normalize_link(link).ok_or_else(|| SourceError::Unsupported("invalid link".into()))?;
        match kind {
            LinkKind::Magnet => self.resolve_magnet(link.trim(), normalized).await,
            LinkKind::Http => self.resolve_hoster(link.trim(), normalized).await,
        }
    }

    async fn open_file(
        &self,
        link: &ResolvedLink,
        file_index: usize,
    ) -> Result<Box<dyn ByteSource>, SourceError> {
        let f = link
            .files
            .get(file_index)
            .ok_or_else(|| SourceError::Unexpected("file index out of range".into()))?;
        let hoster_link = f
            .source_file_id
            .clone()
            .ok_or_else(|| SourceError::Unexpected("file has no link".into()))?;
        let cached = self.take_cached_unlock(&hoster_link);
        Ok(Box::new(AllDebridSource {
            client: Arc::clone(&self.client),
            hoster_link,
            cached: tokio::sync::Mutex::new(cached),
            current: tokio::sync::Mutex::new(None),
        }))
    }
}

/// Byte source that reuses an unlock cached by `resolve` when available,
/// unlocks lazily otherwise, and re-unlocks once when a download URL expires.
pub struct AllDebridSource {
    client: Arc<AllDebridClient>,
    hoster_link: String,
    cached: tokio::sync::Mutex<Option<CachedUnlock>>,
    current: tokio::sync::Mutex<Option<HttpByteSource>>,
}

impl AllDebridSource {
    async fn fresh(&self) -> Result<HttpByteSource, SourceError> {
        let (url, _) = self.client.download_url(&self.hoster_link).await?;
        Ok(HttpByteSource::with_client(
            self.client.http.clone(),
            url,
            self.client.cfg.policy,
        ))
    }

    async fn open_cached_or_fresh(&self) -> Result<HttpByteSource, SourceError> {
        let cached = self.cached.lock().await.take();
        match cached {
            Some(CachedUnlock::Ready(url)) => Ok(HttpByteSource::with_client(
                self.client.http.clone(),
                url,
                self.client.cfg.policy,
            )),
            Some(CachedUnlock::Delayed(id)) => {
                let url = self.client.poll_delayed(&id).await?;
                Ok(HttpByteSource::with_client(
                    self.client.http.clone(),
                    url,
                    self.client.cfg.policy,
                ))
            }
            None => self.fresh().await,
        }
    }
}

#[async_trait]
impl ByteSource for AllDebridSource {
    async fn open(&self, offset: u64) -> Result<OpenedStream, SourceError> {
        self.open_inner(offset, None).await
    }

    async fn open_range(&self, start: u64, end: u64) -> Result<OpenedStream, SourceError> {
        self.open_inner(start, Some(end)).await
    }
}

impl AllDebridSource {
    async fn open_inner(&self, offset: u64, end: Option<u64>) -> Result<OpenedStream, SourceError> {
        let mut cur = self.current.lock().await;
        if cur.is_none() {
            *cur = Some(self.open_cached_or_fresh().await?);
        }
        let res = match end {
            Some(e) => cur.as_ref().unwrap().open_range(offset, e).await,
            None => cur.as_ref().unwrap().open(offset).await,
        };
        match res {
            Err(SourceError::Expired) => {
                tracing::info!("download URL expired; requesting a new one from AllDebrid");
                *cur = Some(self.fresh().await?);
                match end {
                    Some(e) => cur.as_ref().unwrap().open_range(offset, e).await,
                    None => cur.as_ref().unwrap().open(offset).await,
                }
            }
            other => other,
        }
    }
}
