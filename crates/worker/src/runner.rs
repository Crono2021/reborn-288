//! Standalone mode: link → AllDebrid → engine → NZB + manifest on disk.
//! The same runner executes coordinator jobs (the coordinator only supplies
//! the link and receives the NZB).

use crate::config::{
    NetworkSettings, Paths, ProxyProvider, UsenetProfile, WorkerConfig, write_private,
};
use crate::nzb_source::NzbFetch;
use crate::schedule::{Availability, Scheduler};
use crate::secrets::{SecretStore, names};
use reborn_core::Secret;
use reborn_nntp::NntpConfig;
use reborn_provider_alldebrid::{AllDebridConfig, AllDebridProvider};
use reborn_providers::net_guard::{
    NetPolicy, ProxyConfig, check_url, guarded_client, guarded_client_with_proxy,
};
use reborn_providers::{ByteSource, ResolvedLink, SourceError, SourceFile, SourceProvider};
use reborn_transfer::ConnectionSplit;
use reborn_transfer::engine::FileInput;
use reborn_transfer::*;
use sha2::Digest;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

const NZBINDEX_DOWNLOAD: &str = "https://nzbindex.com/download/";

/// True for links resolved through an NZB index (fetched from Usenet) rather
/// than through AllDebrid.
pub(crate) fn is_nzb_index_link(link: &str) -> bool {
    reborn_provider_alldebrid::normalize_link(link)
        .as_deref()
        .is_some_and(|url| url.starts_with(NZBINDEX_DOWNLOAD))
}

enum LinkSource {
    AllDebrid(AllDebridProvider),
    Usenet(Vec<Arc<dyn ByteSource>>),
}

impl LinkSource {
    async fn open(
        &self,
        link: &ResolvedLink,
        index: usize,
    ) -> Result<Arc<dyn ByteSource>, SourceError> {
        match self {
            Self::AllDebrid(provider) => Ok(Arc::from(provider.open_file(link, index).await?)),
            Self::Usenet(sources) => Ok(sources[index].clone()),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum WorkerError {
    #[error("not configured: {0}")]
    NotConfigured(String),
    #[error("account problem, worker stopped: {0}")]
    AccountProblem(String),
    #[error("source: {0}")]
    Source(#[from] SourceError),
    #[error("transfer: {0}")]
    Transfer(#[from] TransferError),
    #[error("secrets: {0}")]
    Secrets(#[from] crate::secrets::SecretError),
    #[error("I/O: {0}")]
    Io(#[from] std::io::Error),
    #[error("{0}")]
    Other(String),
}

impl WorkerError {
    pub fn is_account_problem(&self) -> bool {
        match self {
            WorkerError::AccountProblem(_) => true,
            WorkerError::Source(e) => e.is_account_problem(),
            WorkerError::Transfer(e) => e.is_account_problem(),
            _ => false,
        }
    }

    /// The job can never succeed, whichever worker tries it.
    pub fn is_permanent(&self) -> bool {
        match self {
            WorkerError::Source(e) => e.is_permanent(),
            WorkerError::Transfer(e) => e.is_permanent(),
            _ => false,
        }
    }

    /// The run was cancelled by its control token (e.g. graceful shutdown).
    pub fn is_cancelled(&self) -> bool {
        matches!(self, WorkerError::Transfer(TransferError::Cancelled))
    }
}

/// Test hooks: point AllDebrid at a mock and relax the network policy.
#[derive(Debug, Clone)]
pub struct Overrides {
    pub alldebrid_base_url: Option<String>,
    pub ip_check_url: Option<String>,
    pub policy: NetPolicy,
    pub retry_base: Duration,
    pub schedule_tick: Duration,
}

impl Default for Overrides {
    fn default() -> Self {
        Self {
            alldebrid_base_url: None,
            ip_check_url: None,
            policy: NetPolicy::STRICT,
            retry_base: Duration::from_secs(15),
            schedule_tick: Duration::from_secs(15),
        }
    }
}

/// Pre-transfer duplicate hook: runs right after link resolution and
/// `ByteSource` opening, before any NNTP connection or upload starts.
#[async_trait::async_trait]
pub(crate) trait DuplicateChecker: Send + Sync {
    async fn is_duplicate(&self, inputs: &[FileInput]) -> bool;
}

/// Computes the 3-window [`reborn_core::SampleHasher`] fingerprint directly
/// from a [`ByteSource`] using parallel HTTP `Range` reads (~192 KiB total).
///
/// Returns `None` without downloading the full file if the origin does not
/// honour `Range` requests, if cancelled, or on any transient I/O error.
pub(crate) async fn compute_source_sample_hash(
    source: &dyn ByteSource,
    file_size: u64,
    control: &TransferControl,
) -> Option<String> {
    use futures::StreamExt;
    let ranges = reborn_core::sample_ranges(file_size);
    let slice = ranges.as_slice();
    if slice.is_empty() {
        return reborn_core::SampleHasher::new(0).finalize_hex();
    }

    async fn read_window(
        source: &dyn ByteSource,
        start: u64,
        end: u64,
        control: &TransferControl,
    ) -> Option<Vec<u8>> {
        let need = (end - start) as usize;
        let timeout = std::time::Duration::from_secs(15);
        let fut = async {
            let mut opened = source.open_range(start, end).await.ok()?;
            if opened.start_offset != start {
                // Server ignored Range: abort immediately without reading the file.
                return None;
            }
            let mut buf = Vec::with_capacity(need);
            while buf.len() < need {
                let next = tokio::select! {
                    n = opened.stream.next() => n,
                    _ = control.token().cancelled() => return None,
                };
                match next {
                    Some(Ok(chunk)) => {
                        let take = (need - buf.len()).min(chunk.len());
                        buf.extend_from_slice(&chunk[..take]);
                    }
                    _ => return None,
                }
            }
            Some(buf)
        };
        tokio::time::timeout(timeout, fut).await.ok().flatten()
    }

    let mut hasher = reborn_core::SampleHasher::new(file_size);
    match slice {
        [(s0, e0)] => {
            let b0 = read_window(source, *s0, *e0, control).await?;
            hasher.update(*s0, &b0);
        }
        [(s0, e0), (s1, e1), (s2, e2)] => {
            // Read head, mid, and tail in parallel: 1 RTT instead of 3.
            let (b0, b1, b2) = tokio::join!(
                read_window(source, *s0, *e0, control),
                read_window(source, *s1, *e1, control),
                read_window(source, *s2, *e2, control),
            );
            let (b0, b1, b2) = (b0?, b1?, b2?);
            hasher.update(*s0, &b0);
            hasher.update(*s1, &b1);
            hasher.update(*s2, &b2);
        }
        _ => return None,
    }
    hasher.finalize_hex()
}

struct CachedAllDebrid {
    key_fp: String,
    base_url: Option<String>,
    proxy_fp: Option<String>,
    provider: AllDebridProvider,
}

pub struct WorkerContext {
    pub paths: Paths,
    pub config: WorkerConfig,
    pub secrets: Arc<dyn SecretStore>,
    pub limits: Arc<Limits>,
    pub store: CheckpointStore,
    pub scheduler: Arc<tokio::sync::Mutex<Scheduler>>,
    /// Simultaneous transfers allowed (`limits.max_concurrent_jobs`, default 1).
    pub job_slots: Arc<tokio::sync::Semaphore>,
    pub overrides: Overrides,
    pub replica: Arc<crate::replica::ReplicaRuntime>,
    /// Last error, coordinator contact, network figures (shared on reload).
    pub status: Arc<crate::status::RuntimeStatus>,
    /// Persistent pool of authenticated NNTP posting connections shared across
    /// files and consecutive jobs.
    pub nntp_pool: Arc<reborn_transfer::NntpPool>,
    /// Live HTTP proxy settings (shared across reloads so toggling the proxy
    /// takes effect immediately without restarting the worker or application).
    pub network: Arc<std::sync::RwLock<NetworkSettings>>,
    /// Connection budget shared by the foreground coordinated job and its tail.
    upload_gate: std::sync::Mutex<Option<(usize, Arc<tokio::sync::Semaphore>)>>,
    /// Cached AllDebrid client (reuses HTTP/TLS keep-alive pool across jobs).
    alldebrid_cache: std::sync::Mutex<Option<CachedAllDebrid>>,
}

/// Live view of a running job (UI, coordinator heartbeats).
#[derive(Default)]
pub struct RunObserver {
    pub progress: std::sync::Mutex<Vec<Arc<Progress>>>,
    /// Provider content id after resolving (e.g. `btih:…`). Not a file hash.
    pub source_id: std::sync::Mutex<Option<String>>,
    pub files: std::sync::Mutex<Vec<(String, Option<u64>)>>,
    /// True while waiting for a free transfer slot.
    pub queued: std::sync::atomic::AtomicBool,
    /// Signals that the run loop can prefetch the next job's link.
    pub on_finalize: Option<reborn_transfer::job::OnFinalize>,
    /// Signals that the last data file has been read and queued for posting.
    pub on_tail: Option<reborn_transfer::job::OnFinalize>,
}

impl RunObserver {
    pub fn totals(&self) -> reborn_transfer::ProgressSnapshot {
        let v = self.progress.lock().unwrap();
        let mut t = reborn_transfer::ProgressSnapshot::default();
        for p in v.iter() {
            let s = p.snapshot();
            t.total_bytes += s.total_bytes;
            t.total_segments += s.total_segments;
            t.bytes_downloaded += s.bytes_downloaded;
            t.bytes_uploaded += s.bytes_uploaded;
            t.bytes_confirmed += s.bytes_confirmed;
            t.segments_confirmed += s.segments_confirmed;
            t.segments_skipped += s.segments_skipped;
            t.post_retries += s.post_retries;
            t.connections_open += s.connections_open;
        }
        t
    }
}

/// Accounts one job uses (see [`WorkerContext::plan_accounts`]).
pub(crate) struct AccountPlan {
    accounts: Vec<engine::PostAccount>,
    split: Option<Arc<ConnectionSplit>>,
    pub(crate) fetch: Option<NzbFetch>,
    newsgroups: Vec<String>,
    segment_size: u64,
}

#[derive(Debug, Clone)]
pub struct JobResult {
    pub job_id: String,
    pub nzb_path: PathBuf,
    pub manifest_path: PathBuf,
    pub nzb_xml: String,
    pub outcome: JobOutcome,
}

/// Stable 128-bit hex id from parts.
pub fn stable_id(parts: &[&str]) -> String {
    let mut h = sha2::Sha256::new();
    for p in parts {
        h.update((p.len() as u64).to_le_bytes());
        h.update(p.as_bytes());
    }
    data_encoding::HEXLOWER.encode(&h.finalize()[..16])
}

impl WorkerContext {
    pub fn open(
        paths: Paths,
        config: WorkerConfig,
        secrets: Arc<dyn SecretStore>,
    ) -> Result<Self, WorkerError> {
        std::fs::create_dir_all(&paths.data_dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&paths.data_dir, std::fs::Permissions::from_mode(0o700))?;
        }
        let store = CheckpointStore::open(&paths.checkpoint_db())
            .map_err(|e| WorkerError::Other(e.to_string()))?;
        let limits = Arc::new(Limits::new(config.limits.download, config.limits.upload));
        let scheduler = Scheduler::load(config.schedule.clone(), &paths.counters_file());
        let slots = config.limits.max_concurrent_jobs.max(1);
        let network = Arc::new(std::sync::RwLock::new(config.network.clone()));
        Ok(Self {
            paths,
            config,
            secrets,
            limits,
            store,
            scheduler: Arc::new(tokio::sync::Mutex::new(scheduler)),
            job_slots: Arc::new(tokio::sync::Semaphore::new(slots)),
            overrides: Overrides::default(),
            replica: Arc::default(),
            status: Arc::default(),
            nntp_pool: Arc::new(reborn_transfer::NntpPool::new()),
            network,
            upload_gate: std::sync::Mutex::new(None),
            alldebrid_cache: std::sync::Mutex::new(None),
        })
    }

    /// Resolves the active explicit proxy for `provider` from the live
    /// [`NetworkSettings`]. Returns `Ok(None)` when proxying is disabled.
    pub fn proxy_for(&self, provider: ProxyProvider) -> Result<Option<ProxyConfig>, WorkerError> {
        let net = self.network.read().unwrap().clone();
        if !net.enabled {
            return Ok(None);
        }
        let p = net.provider(provider);
        if !p.enabled {
            return Ok(None);
        }
        let url = p.url.clone().ok_or_else(|| {
            WorkerError::NotConfigured(format!("proxy URL for '{}'", provider.as_str()))
        })?;
        let password = match &p.username {
            Some(_) => self
                .secrets
                .get(&names::proxy_password(provider.as_str()))?,
            None => None,
        };
        let cfg = ProxyConfig {
            url,
            username: p.username.clone(),
            password,
        };
        cfg.validate()
            .map_err(|e| WorkerError::Other(e.to_string()))?;
        Ok(Some(cfg))
    }

    pub fn alldebrid(&self) -> Result<AllDebridProvider, WorkerError> {
        let key = self
            .secrets
            .get(names::ALLDEBRID_API_KEY)?
            .ok_or_else(|| WorkerError::NotConfigured("AllDebrid API key".into()))?;
        let key_fp = stable_id(&["alldebrid-key", key.expose()]);
        let base_override = self.overrides.alldebrid_base_url.clone();
        let proxy = self.proxy_for(ProxyProvider::Alldebrid)?;
        let proxy_fp = proxy.as_ref().map(|p| {
            stable_id(&[
                "proxy",
                &p.url,
                p.username.as_deref().unwrap_or(""),
                p.password.as_ref().map_or("", Secret::expose),
            ])
        });
        if let Some(cached) = self.alldebrid_cache.lock().unwrap().as_ref()
            && cached.key_fp == key_fp
            && cached.base_url == base_override
            && cached.proxy_fp == proxy_fp
        {
            return Ok(cached.provider.clone());
        }
        let mut cfg = AllDebridConfig::new(key);
        if let Some(b) = &base_override {
            cfg.base_url = b.clone();
        }
        cfg.policy = self.overrides.policy;
        cfg.proxy = proxy;
        let provider = AllDebridProvider::new(cfg)?;
        *self.alldebrid_cache.lock().unwrap() = Some(CachedAllDebrid {
            key_fp,
            base_url: base_override,
            proxy_fp,
            provider: provider.clone(),
        });
        Ok(provider)
    }

    /// Resolves hoster metadata with the same retry policy
    /// as a normal run, without opening any Usenet socket. Used to prefetch
    /// the next assignment's link while the current job is still uploading.
    /// NZB-index links are resolved through Usenet at run time instead, so
    /// they return `Ok(None)` (nothing to prepare).
    pub async fn resolve_for_prefetch(
        &self,
        link: &str,
        max_attempts: u32,
    ) -> Result<Option<ResolvedLink>, WorkerError> {
        if is_nzb_index_link(link) {
            return Ok(None);
        }
        let provider = self.alldebrid()?;
        self.with_retries(max_attempts, || provider.resolve(link))
            .await
            .map(Some)
    }

    pub fn profile(&self) -> Result<&UsenetProfile, WorkerError> {
        self.config
            .active_profile()
            .ok_or_else(|| WorkerError::NotConfigured("Usenet profile".into()))
    }

    pub fn nntp_config(&self, p: &UsenetProfile) -> Result<NntpConfig, WorkerError> {
        let mut c = NntpConfig::new(&p.host, p.port, p.tls);
        c.ca_pem = p.ca_pem.clone();
        if let Some(u) = &p.username {
            let pass = self
                .secrets
                .get(&names::usenet_password(&p.name))?
                .ok_or_else(|| {
                    WorkerError::NotConfigured(format!("password for Usenet profile '{}'", p.name))
                })?;
            c = c.with_credentials(u, pass);
        }
        Ok(c)
    }

    /// Connections of `p` one job may open: the profile's share of the
    /// account, divided between the transfers that may run at once (they
    /// all use the same account).
    fn job_connections(&self, p: &UsenetProfile) -> usize {
        (p.connections() / self.config.limits.max_concurrent_jobs.max(1)).max(1)
    }

    /// Which jobs this worker can fetch, from its configuration: `(NZBs,
    /// hoster links)`. NZBs need a Usenet source profile; hoster links an
    /// AllDebrid key.
    /// Anonymous fingerprint of the AllDebrid account (a truncated hash of
    /// the key, never the key) so the coordinator can have a link reported
    /// down re-checked by a different account. `None` without a key.
    pub fn source_account(&self) -> Option<String> {
        let key = self.secrets.get(names::ALLDEBRID_API_KEY).ok()??;
        Some(stable_id(&["reborn/alldebrid-account/v1", key.expose()]))
    }

    pub fn source_capabilities(&self) -> (bool, bool) {
        let nzb = self.config.accepts_nzb_links() && self.config.source_profile().is_some();
        let hoster = self.config.accepts_hoster_links()
            && matches!(self.secrets.get(names::ALLDEBRID_API_KEY), Ok(Some(_)));
        (nzb, hoster)
    }

    /// Profile NZB articles are downloaded from.
    pub fn source_profile(&self) -> Result<&UsenetProfile, WorkerError> {
        self.config
            .source_profile()
            .ok_or_else(|| WorkerError::NotConfigured("Usenet source profile".into()))
    }

    /// How one job uses the Usenet accounts: who posts with how many
    /// connections and how NZB articles are fetched.
    ///
    /// * Upload accounts all post at once (their connections add up).
    /// * An NZB job that downloads from an upload account shares it: alone
    ///   it is split adaptively (D35); next to other upload accounts it
    ///   gives half its connections to the download.
    pub(crate) fn plan_accounts(&self, nzb_job: bool) -> Result<AccountPlan, WorkerError> {
        self.plan_accounts_only(nzb_job, self.config.collaborate_upload_choice())
    }

    /// Like [`Self::plan_accounts`]; with `only`, posts with that upload
    /// account alone (a local upload where the user picked one).
    pub(crate) fn plan_accounts_only(
        &self,
        nzb_job: bool,
        only: Option<&str>,
    ) -> Result<AccountPlan, WorkerError> {
        let mut uploads = self.config.upload_profiles();
        if let Some(name) = only {
            uploads.retain(|p| p.name == name);
            if uploads.is_empty() {
                return Err(WorkerError::NotConfigured(format!(
                    "Usenet upload profile '{name}'"
                )));
            }
        }
        if uploads.is_empty() {
            return Err(WorkerError::NotConfigured("Usenet upload profile".into()));
        }
        let source = if nzb_job {
            Some(self.source_profile()?)
        } else {
            None
        };
        let mut post: Vec<(&UsenetProfile, usize)> = uploads
            .iter()
            .map(|p| (*p, self.job_connections(p)))
            .collect();
        let shared = source.and_then(|s| post.iter().position(|(p, _)| p.same_account(s)));
        let mut split = None;
        let mut fetch = None;
        match (source, shared) {
            (None, _) => {}
            (Some(_), Some(i)) if post.len() == 1 => {
                let c = post[i].1;
                if c >= 2 {
                    let sp = ConnectionSplit::adaptive(c);
                    fetch = Some(NzbFetch::with_split(Arc::clone(&sp)));
                    split = Some(sp);
                } else {
                    fetch = Some(NzbFetch::SEQUENTIAL);
                }
            }
            (Some(_), Some(i)) => {
                let c = post[i].1;
                let down = (c - c / 2).max(1);
                if c / 2 == 0 {
                    post.remove(i);
                } else {
                    post[i].1 = c / 2;
                }
                fetch = Some(NzbFetch {
                    connections: down,
                    pipeline: crate::nzb_source::DEFAULT_PIPELINE,
                    split: None,
                });
            }
            (Some(src), None) => {
                fetch = Some(NzbFetch {
                    connections: self.job_connections(src),
                    pipeline: crate::nzb_source::DEFAULT_PIPELINE,
                    split: None,
                });
            }
        }
        let accounts = post
            .into_iter()
            .map(|(p, connections)| {
                Ok(engine::PostAccount {
                    nntp: self.nntp_config(p)?,
                    connections,
                })
            })
            .collect::<Result<Vec<_>, WorkerError>>()?;
        Ok(AccountPlan {
            accounts,
            split,
            fetch,
            newsgroups: uploads[0].newsgroups.clone(),
            segment_size: uploads[0].segment_size.0,
        })
    }

    pub(crate) fn can_overlap(&self, link: &str) -> bool {
        !is_nzb_index_link(link) && self.config.upload_profiles().len() == 1
    }

    pub(crate) fn engine(
        &self,
        plan: &AccountPlan,
        par2_allowed: bool,
        coordinated: bool,
    ) -> Result<Engine, WorkerError> {
        let mut cfg = EngineConfig {
            segment_size: plan.segment_size,
            buffer_budget: self.config.limits.buffer_budget.0,
            nntp_connections: plan.accounts.iter().map(|a| a.connections).sum(),
            newsgroups: plan.newsgroups.clone(),
            split: plan.split.clone(),
            obfuscation: self.config.obfuscation,
            par2: if par2_allowed {
                self.config.par2
            } else {
                reborn_transfer::Par2Config::disabled()
            },
            ..Default::default()
        };
        // When using the default buffer budget, scale it automatically so high
        // connection counts (>30) are never starved by the 64 MiB permit cap.
        if cfg.buffer_budget == reborn_transfer::engine::DEFAULT_BUFFER_BUDGET {
            let recommended = cfg.recommended_buffer_budget().min(256 * 1024 * 1024);
            if recommended > cfg.buffer_budget {
                cfg.buffer_budget = recommended;
            }
        }
        let mut engine = Engine::with_accounts(
            cfg,
            plan.accounts.clone(),
            self.store.clone(),
            Arc::clone(&self.limits),
        )?
        .with_pool(Arc::clone(&self.nntp_pool));
        if coordinated
            && plan.split.is_none()
            && let [account] = plan.accounts.as_slice()
        {
            let count = account.connections;
            let mut gate = self.upload_gate.lock().unwrap();
            if gate.as_ref().is_none_or(|(size, _)| *size != count) {
                *gate = Some((count, Arc::new(tokio::sync::Semaphore::new(count))));
            }
            engine = engine.with_connection_gate(Arc::clone(&gate.as_ref().unwrap().1));
        }
        Ok(engine)
    }

    pub fn output_dir(&self) -> PathBuf {
        self.config
            .output_dir
            .clone()
            .unwrap_or_else(|| self.paths.default_output_dir())
    }

    /// Current availability according to breaks/quotas/schedule.
    pub async fn availability(&self) -> Availability {
        self.scheduler
            .lock()
            .await
            .availability(jiff::Timestamp::now())
    }

    /// Transfers every file behind `link`. `max_attempts` limits automatic
    /// resumptions after retryable errors (network, expired URLs, 429).
    pub async fn run_link(
        &self,
        link: &str,
        control: &TransferControl,
        observer: Option<Arc<RunObserver>>,
        max_attempts: u32,
    ) -> Result<JobResult, WorkerError> {
        self.run_link_with_options(
            link,
            control,
            observer,
            max_attempts,
            true,
            None,
            None,
            false,
        )
        .await
    }

    /// Same as [`Self::run_link`], allowing coordinated runs to disable PAR2
    /// when connected to an older coordinator that does not advertise
    /// `accepts_par2_companions`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn run_link_with_options(
        &self,
        link: &str,
        control: &TransferControl,
        observer: Option<Arc<RunObserver>>,
        max_attempts: u32,
        par2_allowed: bool,
        replica_generation: Option<(&str, u32)>,
        dup_checker: Option<Arc<dyn DuplicateChecker>>,
        coordinated: bool,
    ) -> Result<JobResult, WorkerError> {
        let r = self
            .run_link_inner(
                link,
                None,
                control,
                observer,
                max_attempts,
                par2_allowed,
                replica_generation,
                dup_checker,
                coordinated,
            )
            .await;
        match &r {
            Ok(_) => self.status.clear_error(),
            Err(WorkerError::Transfer(TransferError::Cancelled)) => {}
            Err(_) if control.is_cancelled() => {}
            Err(e) => self.status.record_worker_error(e, false),
        }
        r
    }

    /// Like [`Self::run_link_with_options`], but skips metadata resolution
    /// using a link resolved while a previous job was
    /// still uploading. The caller checks staleness (resolved links expire)
    /// and falls back to [`Self::run_link_with_options`].
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn run_prefetched(
        &self,
        link: &str,
        resolved: &ResolvedLink,
        control: &TransferControl,
        observer: Option<Arc<RunObserver>>,
        max_attempts: u32,
        par2_allowed: bool,
        replica_generation: Option<(&str, u32)>,
        dup_checker: Option<Arc<dyn DuplicateChecker>>,
    ) -> Result<JobResult, WorkerError> {
        let r = self
            .run_link_inner(
                link,
                Some(resolved),
                control,
                observer,
                max_attempts,
                par2_allowed,
                replica_generation,
                dup_checker,
                true,
            )
            .await;
        match &r {
            Ok(_) => self.status.clear_error(),
            Err(WorkerError::Transfer(TransferError::Cancelled)) => {}
            Err(_) if control.is_cancelled() => {}
            Err(e) => self.status.record_worker_error(e, false),
        }
        r
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_link_inner(
        &self,
        link: &str,
        prefetched: Option<&ResolvedLink>,
        control: &TransferControl,
        observer: Option<Arc<RunObserver>>,
        max_attempts: u32,
        par2_allowed: bool,
        replica_generation: Option<(&str, u32)>,
        dup_checker: Option<Arc<dyn DuplicateChecker>>,
        coordinated: bool,
    ) -> Result<JobResult, WorkerError> {
        // Respect the simultaneous-transfer limit (queued until a slot frees).
        // The coordinated loop admits one foreground job and one gated tail.
        let _slot = if coordinated && self.can_overlap(link) {
            None
        } else {
            if let Some(o) = &observer {
                o.queued.store(true, Ordering::Relaxed);
            }
            Some(tokio::select! {
                p = Arc::clone(&self.job_slots).acquire_owned() => p.map_err(|_| WorkerError::Other("worker shutting down".into()))?,
                _ = control.token().cancelled() => return Err(WorkerError::Transfer(TransferError::Cancelled)),
            })
        };
        let _transfer = tokio::select! {
            guard = self.replica.begin_transfer() => guard,
            _ = control.token().cancelled() => return Err(WorkerError::Transfer(TransferError::Cancelled)),
        };
        if let Some(o) = &observer {
            o.queued.store(false, Ordering::Relaxed);
        }
        let normalized = reborn_provider_alldebrid::normalize_link(link);
        let nzb_link = normalized
            .as_deref()
            .filter(|url| url.starts_with(NZBINDEX_DOWNLOAD));
        // Which accounts post and fetch (see `plan_accounts`).
        let plan = self.plan_accounts(nzb_link.is_some())?;
        let engine = self.engine(&plan, par2_allowed, coordinated)?;
        let (source, resolved) = if let Some(pre) = prefetched.filter(|_| nzb_link.is_none()) {
            // Resolved while a previous job was still uploading: reuse it.
            let provider = self.alldebrid()?;
            (LinkSource::AllDebrid(provider), pre.clone())
        } else if let Some(nzb_link) = nzb_link {
            // Release any idle upload sockets before `resolve_nzb` inspects
            // or downloads from Usenet so shared accounts never exceed their
            // connection limit (even if profiles differ in port or TLS).
            self.nntp_pool.close_all().await;
            let fetch = plan.fetch.clone().unwrap_or(NzbFetch::SEQUENTIAL);
            tokio::select! {
                result = self.with_retries(max_attempts, || self.resolve_nzb(nzb_link, fetch.clone())) => result?,
                _ = control.token().cancelled() => return Err(WorkerError::Transfer(TransferError::Cancelled)),
            }
        } else {
            let provider = self.alldebrid()?;
            let resolved = self
                .with_retries(max_attempts, || provider.resolve(link))
                .await?;
            (LinkSource::AllDebrid(provider), resolved)
        };
        let job_id = match replica_generation {
            Some((job, generation)) if generation > 0 => stable_id(&[
                "replica",
                job,
                &generation.to_string(),
                &resolved.normalized_link,
            ]),
            _ => stable_id(&["job", &resolved.normalized_link]),
        };
        let count = resolved.files.len();
        let progress: Vec<Arc<Progress>> =
            (0..count).map(|_| Arc::new(Progress::default())).collect();
        if let Some(o) = &observer {
            *o.progress.lock().unwrap() = progress.clone();
            *o.source_id.lock().unwrap() = resolved.source_id.clone();
            *o.files.lock().unwrap() = resolved
                .files
                .iter()
                .map(|f| (f.name.clone(), f.size))
                .collect();
        }

        let accounted = Arc::new(std::sync::Mutex::new((0u64, 0u64)));
        let started = std::time::Instant::now();
        let supervisor = self.spawn_supervisor(
            control.clone(),
            progress.clone(),
            Arc::clone(&accounted),
            None,
        );
        let result = async {
            let mut attempt = 0;
            let mut reset_done = false;
            // Size per file: starts as announced by AllDebrid; may be replaced
            // by the size the download server reports (see recovery below).
            let mut sizes: Vec<Option<u64>> = resolved.files.iter().map(|f| f.size).collect();
            let file_id_of = |i: usize, size: u64| {
                stable_id(&["file", &job_id, &i.to_string(), &resolved.files[i].name, &size.to_string()])
            };
            loop {
                let mut inputs = Vec::with_capacity(count);
                for (i, f) in resolved.files.iter().enumerate() {
                    if sizes[i].is_none()
                        && let LinkSource::AllDebrid(provider) = &source
                    {
                        sizes[i] = server_size(provider, &resolved, i).await;
                    }
                    let size = sizes[i].ok_or_else(|| WorkerError::Other(format!("size of '{}' unknown", f.name)))?;
                    let src = source.open(&resolved, i).await?;
                    inputs.push(FileInput {
                        file_id: file_id_of(i, size),
                        job_id: job_id.clone(),
                        file_index: i,
                        file_count: count,
                        original_name: f.name.clone(),
                        path: f.path.clone(),
                        size,
                        source: src,
                    });
                }
                if attempt == 0
                    && !reset_done
                    && let Some(checker) = &dup_checker
                    && checker.is_duplicate(&inputs).await
                {
                    return Err(WorkerError::Transfer(TransferError::Cancelled));
                }
                match transfer_job_with_hooks(
                    &engine,
                    &job_id,
                    inputs,
                    control,
                    &progress,
                    JobHooks {
                        on_prefetch: observer.as_ref().and_then(|o| o.on_finalize.clone()),
                        on_tail: observer.as_ref().and_then(|o| o.on_tail.clone()),
                    },
                )
                .await
                {
                    Ok(o) => return Ok(o),
                    Err(e) if e.is_account_problem() => return Err(WorkerError::AccountProblem(e.to_string())),
                    Err(TransferError::SourceChanged(why))
                        if let LinkSource::AllDebrid(provider) = &source
                        && !reset_done && !control.is_cancelled() => {
                        // Controlled recovery: start the unfinished files over
                        // with fresh Message-IDs; old ones are kept as orphans.
                        reset_done = true;
                        self.status.record_error(
                            crate::status::ErrorKind::SourceChanged,
                            &format!("source content changed: {why}"),
                            true,
                        );
                        tracing::warn!(reason = %why, "source content changed; restarting unfinished files");
                        let job = job_id.clone();
                        let why2 = why.clone();
                        let complete: std::collections::HashSet<String> = self
                            .store
                            .run(move |s| {
                                let mut complete = std::collections::HashSet::new();
                                for f in s.files_of_job(&job)? {
                                    if f.status == reborn_transfer::checkpoint::FileStatus::Complete {
                                        complete.insert(f.file_id);
                                    } else {
                                        s.reset_file(&f.file_id, &format!("source changed: {why2}"))?;
                                    }
                                }
                                Ok(complete)
                            })
                            .await
                            .map_err(|e| WorkerError::Other(e.to_string()))?;
                        // The announced size itself may be what is wrong
                        // (AllDebrid metadata disagreeing with the download
                        // server). For unfinished files, trust the server: a
                        // new size gives a new file id, so the file starts
                        // over cleanly, like the reset above.
                        let mut changed = false;
                        let mut superseded_file_ids = Vec::new();
                        for (i, size) in sizes.iter_mut().enumerate() {
                            if size.is_some_and(|s| complete.contains(&file_id_of(i, s))) {
                                continue;
                            }
                            if let Some(actual) = server_size(provider, &resolved, i).await
                                && Some(actual) != *size
                            {
                                tracing::warn!(
                                    file = i + 1,
                                    announced = ?size,
                                    actual,
                                    "announced size differs from the download server; using the server's"
                                );
                                if let Some(old_size) = *size {
                                    superseded_file_ids.push(file_id_of(i, old_size));
                                }
                                *size = Some(actual);
                                changed = true;
                            }
                        }
                        if !superseded_file_ids.is_empty() {
                            let _ = self
                                .store
                                .run(move |s| {
                                    for old_id in superseded_file_ids {
                                        let _ = s.delete_empty_in_progress_file(&old_id)?;
                                    }
                                    Ok(())
                                })
                                .await;
                        }
                        if changed && let Some(o) = &observer {
                            *o.files.lock().unwrap() = resolved
                                .files
                                .iter()
                                .zip(&sizes)
                                .map(|(f, s)| (f.name.clone(), *s))
                                .collect();
                        }
                    }
                    Err(e) if e.is_retryable() && attempt + 1 < max_attempts && !control.is_cancelled() => {
                        attempt += 1;
                        tracing::warn!(attempt, error = %e, "transfer interrupted; resuming from checkpoint");
                        self.status.record_worker_error(&WorkerError::Transfer(e), true);
                        tokio::time::sleep(self.overrides.retry_base * attempt).await;
                    }
                    Err(e) => return Err(e.into()),
                }
            }
        }
        .await;
        supervisor.abort();
        self.settle_accounting(&progress, &accounted, started, result.is_ok())
            .await;
        self.export(job_id, result?)
    }

    /// Accounts the traffic the supervisor has not seen yet and, for a
    /// finished job, records it in the persisted counters.
    pub(crate) async fn settle_accounting(
        &self,
        progress: &[Arc<Progress>],
        accounted: &std::sync::Mutex<(u64, u64)>,
        started: std::time::Instant,
        finished: bool,
    ) {
        let mut s = self.scheduler.lock().await;
        let tail = started.elapsed().as_secs() % self.overrides.schedule_tick.as_secs().max(1);
        account(&mut s, progress, accounted, tail);
        if finished {
            s.record_job_finished(jiff::Timestamp::now());
        }
        let _ = s.save(&self.paths.counters_file());
    }

    async fn resolve_nzb(
        &self,
        link: &str,
        fetch: NzbFetch,
    ) -> Result<(LinkSource, ResolvedLink), SourceError> {
        let guid = link
            .strip_prefix(NZBINDEX_DOWNLOAD)
            .and_then(|path| path.strip_suffix(".nzb"))
            .filter(|id| {
                id.len() == 36
                    && id.bytes().enumerate().all(|(i, b)| {
                        if matches!(i, 8 | 13 | 18 | 23) {
                            b == b'-'
                        } else {
                            b.is_ascii_hexdigit()
                        }
                    })
            })
            .ok_or_else(|| {
                SourceError::Unsupported("expected a direct NZBIndex NZB link".into())
            })?;
        // The other download accounts (often other backbones) are asked for
        // articles the main one lacks.
        let (nntp, fallbacks) = self
            .download_nntp()
            .map_err(|e| SourceError::Auth(e.to_string()))?;
        let http = guarded_client(NetPolicy::STRICT, reborn_providers::http::USER_AGENT)
            .map_err(|e| SourceError::Network(e.without_url().to_string()))?;
        let mut response = http
            .get(link)
            .timeout(Duration::from_secs(90))
            .send()
            .await
            .map_err(|e| SourceError::Network(e.without_url().to_string()))?;
        let final_url = response.url();
        if final_url.host_str() != Some("nzbindex.com")
            || !final_url.path().ends_with(&format!("/download/{guid}.nzb"))
        {
            return Err(SourceError::Blocked(
                "unexpected NZB source redirect".into(),
            ));
        }
        let status = response.status();
        if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
            return Err(SourceError::RateLimited {
                retry_after_secs: response
                    .headers()
                    .get(reqwest::header::RETRY_AFTER)
                    .and_then(|header| header.to_str().ok())
                    .and_then(|value| value.parse().ok()),
            });
        }
        if status.is_server_error() {
            return Err(SourceError::Temporary(format!(
                "NZBIndex returned {status}"
            )));
        }
        if matches!(
            status,
            reqwest::StatusCode::NOT_FOUND | reqwest::StatusCode::GONE
        ) {
            return Err(SourceError::Gone(format!("NZBIndex returned {status}")));
        }
        if !status.is_success() {
            return Err(SourceError::Unavailable(format!(
                "NZBIndex returned {status}"
            )));
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|e| SourceError::Network(e.without_url().to_string()))?
        {
            if bytes.len() + chunk.len() > reborn_nzb::DEFAULT_MAX_NZB_BYTES {
                return Err(SourceError::Unsupported(
                    "NZB exceeds the import limit".into(),
                ));
            }
            bytes.extend_from_slice(&chunk);
        }
        let xml = reborn_nzb::decode_indexer_xml(bytes)
            .map_err(|e| SourceError::Unexpected(e.to_string()))?;
        let (nzb, _) = reborn_nzb::Nzb::parse_indexer(xml.as_bytes())
            .map_err(|e| SourceError::Unexpected(e.to_string()))?;
        let mut files = Vec::new();
        let mut sources: Vec<Arc<dyn ByteSource>> = Vec::new();
        for file in nzb.files {
            let name = reborn_nzb::published_file_name(&file.subject);
            if is_bin(name) {
                continue;
            }
            let (source, size, name) = crate::nzb_source::NzbByteSource::inspect_with_fallbacks(
                nntp.clone(),
                fallbacks.clone(),
                file,
            )
            .await?;
            let source = source.with_fetch(fetch.clone());
            if is_bin(&name) {
                continue;
            }
            files.push(SourceFile {
                name,
                path: Vec::new(),
                size: Some(size),
                source_file_id: None,
            });
            sources.push(Arc::new(source));
        }
        if files.is_empty() {
            return Err(SourceError::Unsupported(
                "NZB contains no eligible files".into(),
            ));
        }
        Ok((
            LinkSource::Usenet(sources),
            ResolvedLink {
                provider: "NZBIndex".into(),
                normalized_link: link.into(),
                source_id: None,
                files,
            },
        ))
    }

    pub(crate) async fn with_retries<T, F, Fut>(
        &self,
        max_attempts: u32,
        mut f: F,
    ) -> Result<T, WorkerError>
    where
        F: FnMut() -> Fut,
        Fut: std::future::Future<Output = Result<T, SourceError>>,
    {
        let mut attempt = 0;
        loop {
            match f().await {
                Ok(v) => return Ok(v),
                Err(e) if e.is_account_problem() => {
                    return Err(WorkerError::AccountProblem(e.to_string()));
                }
                Err(e) if e.is_transient() && attempt + 1 < max_attempts => {
                    attempt += 1;
                    let wait = match &e {
                        SourceError::RateLimited {
                            retry_after_secs: Some(s),
                        } => Duration::from_secs(*s),
                        _ => self.overrides.retry_base * attempt,
                    };
                    tokio::time::sleep(wait).await;
                }
                Err(e) => return Err(e.into()),
            }
        }
    }

    /// Pauses the transfer whenever breaks/quotas/schedule require it and
    /// resumes it afterwards; accounts traffic into the persisted counters.
    ///
    /// `own_pause` is for «Subir» uploads: they ignore the worker's manual
    /// pause (that belongs to «Colaborar») and follow their own instead,
    /// applied as soon as it changes. Schedule, quotas and breaks still apply.
    pub(crate) fn spawn_supervisor(
        &self,
        control: TransferControl,
        progress: Vec<Arc<Progress>>,
        accounted: Arc<std::sync::Mutex<(u64, u64)>>,
        mut own_pause: Option<tokio::sync::watch::Receiver<bool>>,
    ) -> tokio::task::JoinHandle<()> {
        let sched = Arc::clone(&self.scheduler);
        let file = self.paths.counters_file();
        let tick = self.overrides.schedule_tick;
        let local = own_pause.is_some();
        tokio::spawn(async move {
            let mut paused_by_us = false;
            let mut schedule_ok = true;
            let mut ticks = tokio::time::interval_at(tokio::time::Instant::now() + tick, tick);
            loop {
                let own_paused = own_pause.as_ref().is_some_and(|rx| *rx.borrow());
                let want_pause = !schedule_ok || own_paused;
                if want_pause != paused_by_us {
                    if want_pause {
                        control.pause();
                    } else {
                        control.resume();
                    }
                    paused_by_us = want_pause;
                }
                let ticked = match own_pause.as_mut() {
                    Some(rx) => tokio::select! {
                        _ = ticks.tick() => true,
                        changed = rx.changed() => {
                            if changed.is_err() {
                                own_pause = None;
                            }
                            false
                        }
                    },
                    None => {
                        ticks.tick().await;
                        true
                    }
                };
                if !ticked {
                    continue;
                }
                let now = jiff::Timestamp::now();
                let mut s = sched.lock().await;
                let active = if paused_by_us { 0 } else { tick.as_secs() };
                account(&mut s, &progress, &accounted, active);
                let avail = if local {
                    s.availability_ignoring_pause(now)
                } else {
                    s.availability(now)
                };
                let _ = s.save(&file);
                drop(s);
                let ok = avail.is_available();
                if !ok && schedule_ok {
                    tracing::info!(?avail, "pausing transfer (schedule/quota/break)");
                }
                schedule_ok = ok;
            }
        })
    }

    fn export(&self, job_id: String, outcome: JobOutcome) -> Result<JobResult, WorkerError> {
        let dir = self.output_dir();
        std::fs::create_dir_all(&dir)?;
        let base = job_id.clone();
        let nzb_path = dir.join(format!("{base}.nzb"));
        let manifest_path = dir.join(format!("{base}.manifest.json"));
        let xml = outcome
            .nzb
            .to_xml()
            .map_err(|e| WorkerError::Other(e.to_string()))?;
        write_private(&nzb_path, xml.as_bytes())?;
        write_private(
            &manifest_path,
            &serde_json::to_vec_pretty(&outcome.manifest).unwrap(),
        )?;
        Ok(JobResult {
            job_id,
            nzb_path,
            manifest_path,
            nzb_xml: xml,
            outcome,
        })
    }
}

fn account(
    s: &mut Scheduler,
    progress: &[Arc<Progress>],
    accounted: &std::sync::Mutex<(u64, u64)>,
    active_secs: u64,
) {
    let (d, u) = totals(progress);
    let mut last = accounted.lock().unwrap();
    s.record_activity(
        jiff::Timestamp::now(),
        d.saturating_sub(last.0),
        u.saturating_sub(last.1),
        active_secs,
    );
    *last = (d, u);
}

fn is_bin(name: &str) -> bool {
    name.rsplit_once('.')
        .is_some_and(|(_, ext)| ext.eq_ignore_ascii_case("bin"))
}

fn totals(p: &[Arc<Progress>]) -> (u64, u64) {
    p.iter().fold((0, 0), |(d, u), x| {
        (
            d + x.bytes_downloaded.load(Ordering::Relaxed),
            u + x.bytes_uploaded.load(Ordering::Relaxed),
        )
    })
}

/// Resolves a link with retries for transient errors (used by diagnostics).
pub async fn resolve_link(
    provider: &AllDebridProvider,
    link: &str,
) -> Result<reborn_providers::ResolvedLink, WorkerError> {
    let mut attempt = 0;
    loop {
        match provider.resolve(link).await {
            Ok(r) => return Ok(r),
            Err(e) if e.is_account_problem() => {
                return Err(WorkerError::AccountProblem(e.to_string()));
            }
            Err(e) if e.is_transient() && attempt < 3 => {
                attempt += 1;
                tokio::time::sleep(Duration::from_secs(5 * attempt)).await;
            }
            Err(e) => return Err(e.into()),
        }
    }
}

/// Opens one file of a resolved link as a byte source.
pub async fn open_source(
    provider: &AllDebridProvider,
    link: &reborn_providers::ResolvedLink,
    index: usize,
) -> Result<Box<dyn ByteSource>, WorkerError> {
    Ok(provider.open_file(link, index).await?)
}

/// Total size the download server reports for a file (Content-Length or
/// Content-Range total), or `None` if it cannot be determined. Only the
/// response headers are read; the body is dropped unread.
pub(crate) async fn server_size(
    provider: &AllDebridProvider,
    link: &reborn_providers::ResolvedLink,
    index: usize,
) -> Option<u64> {
    let src = provider.open_file(link, index).await.ok()?;
    let opened = src.open(0).await.ok()?;
    opened.validators.size
}

/// Validates the AllDebrid key without starting any transfer.
pub async fn check_alldebrid(
    ctx: &WorkerContext,
) -> Result<reborn_provider_alldebrid::AccountInfo, WorkerError> {
    Ok(ctx.alldebrid()?.client().account().await?)
}

/// Connects/authenticates to the active Usenet profile without posting.
pub async fn check_usenet(
    ctx: &WorkerContext,
) -> Result<reborn_nntp::ConnectionCheck, WorkerError> {
    check_usenet_profile(ctx, ctx.profile()?).await
}

/// Connects to `profile` once (never posts) to validate it.
pub async fn check_usenet_profile(
    ctx: &WorkerContext,
    profile: &UsenetProfile,
) -> Result<reborn_nntp::ConnectionCheck, WorkerError> {
    let cfg = ctx.nntp_config(profile)?;
    reborn_nntp::check_connection(&cfg).await.map_err(|e| {
        if e.is_account_problem() {
            WorkerError::AccountProblem(e.to_string())
        } else {
            WorkerError::Other(e.to_string())
        }
    })
}

/// Result of an explicit connectivity and public-IP check for an HTTP provider.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct ProxyCheck {
    pub provider: ProxyProvider,
    pub via_proxy: bool,
    /// Display-safe proxy URL (`scheme://host[:port]`, never credentials).
    pub proxy_url: Option<String>,
    pub public_ip: String,
    pub mullvad_exit_ip: Option<bool>,
    pub country: Option<String>,
    pub city: Option<String>,
    pub latency_ms: u64,
}

const DEFAULT_IP_CHECK_ENDPOINTS: &[&str] = &[
    "https://am.i.mullvad.net/json",
    "https://api.ipify.org?format=json",
];

#[derive(serde::Deserialize)]
struct IpProbePayload {
    ip: String,
    #[serde(default)]
    mullvad_exit_ip: Option<bool>,
    #[serde(default)]
    country: Option<String>,
    #[serde(default)]
    city: Option<String>,
}

/// Verifies outbound connectivity and reports the observed public IP for
/// `provider` using its live [`NetworkSettings`] (explicit proxy when enabled,
/// direct `.no_proxy()` otherwise). Never falls back to direct if a proxy is
/// configured and unreachable.
pub async fn check_network_proxy(
    ctx: &WorkerContext,
    provider: ProxyProvider,
) -> Result<ProxyCheck, WorkerError> {
    let proxy = ctx.proxy_for(provider)?;
    let via_proxy = proxy.is_some();
    let proxy_url = proxy.as_ref().and_then(ProxyConfig::display_url);
    let client = guarded_client_with_proxy(
        ctx.overrides.policy,
        reborn_providers::http::USER_AGENT,
        proxy.as_ref(),
    )
    .map_err(|e| WorkerError::Other(reborn_core::redact(&e.to_string())))?;

    let endpoints: Vec<&str> = match &ctx.overrides.ip_check_url {
        Some(url) => vec![url.as_str()],
        None => DEFAULT_IP_CHECK_ENDPOINTS.to_vec(),
    };
    let mut last_err: Option<String> = None;
    for endpoint in endpoints {
        let parsed = url::Url::parse(endpoint)
            .map_err(|_| WorkerError::Other("invalid IP check URL".into()))?;
        check_url(&parsed, ctx.overrides.policy).map_err(|e| WorkerError::Other(e.to_string()))?;
        let started = std::time::Instant::now();
        let resp = match client
            .get(parsed)
            .timeout(Duration::from_secs(10))
            .send()
            .await
        {
            Ok(r) => r,
            Err(e) => {
                let fast_fail = via_proxy && (e.is_connect() || e.is_timeout());
                let msg = reborn_core::redact(&e.without_url().to_string());
                // If a proxy failed at connect/timeout level, fail fast without
                // retrying another endpoint so broken tunnels report promptly.
                if fast_fail {
                    return Err(WorkerError::Other(format!("proxy unreachable: {msg}")));
                }
                last_err = Some(msg);
                continue;
            }
        };
        if !resp.status().is_success() {
            last_err = Some(format!("IP check returned HTTP {}", resp.status().as_u16()));
            continue;
        }
        let body = match resp.bytes().await {
            Ok(b) if b.len() <= 64 * 1024 => b,
            Ok(_) => {
                last_err = Some("IP check response too large".into());
                continue;
            }
            Err(e) => {
                last_err = Some(reborn_core::redact(&e.without_url().to_string()));
                continue;
            }
        };
        let payload: IpProbePayload = match serde_json::from_slice(&body) {
            Ok(p) => p,
            Err(_) => {
                last_err = Some("invalid IP check JSON response".into());
                continue;
            }
        };
        let ip = payload.ip.trim();
        if ip.parse::<std::net::IpAddr>().is_err() {
            last_err = Some("IP check did not return a valid IP address".into());
            continue;
        }
        return Ok(ProxyCheck {
            provider,
            via_proxy,
            proxy_url,
            public_ip: ip.to_string(),
            mullvad_exit_ip: payload.mullvad_exit_ip,
            country: payload.country.filter(|s| !s.trim().is_empty()),
            city: payload.city.filter(|s| !s.trim().is_empty()),
            latency_ms: started.elapsed().as_millis() as u64,
        });
    }
    let detail = last_err.unwrap_or_else(|| "network check failed".into());
    if via_proxy {
        Err(WorkerError::Other(format!("proxy check failed: {detail}")))
    } else {
        Err(WorkerError::Other(detail))
    }
}

/// Helper used by setup flows: store a secret, never echoing it.
pub fn store_secret(store: &dyn SecretStore, name: &str, value: Secret) -> Result<(), WorkerError> {
    store.set(name, &value)?;
    Ok(())
}
