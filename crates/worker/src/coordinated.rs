//! Coordinated mode: the worker pulls jobs from a self-hosted coordinator.
//!
//! What the coordinator can and cannot do (by construction of the protocol):
//! * it sends links and *recommended* limits; the worker applies
//!   `min(local, recommended)`, so a coordinator can only lower limits;
//! * it never receives AllDebrid/Usenet credentials, download URLs or local
//!   paths, and has no way to make the worker run commands or read files;
//! * joining requires the user's explicit consent and can be undone at any
//!   time ([`leave`]).

use crate::runner::{JobResult, RunObserver, WorkerContext, WorkerError};
use crate::schedule::Availability;
use crate::secrets::names;
use reborn_core::{ByteRate, Secret};
use reborn_protocol as proto;
use reborn_providers::SourceError;
use reborn_transfer::{TransferControl, TransferError};
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{Notify, oneshot};
use tokio_util::sync::CancellationToken;

/// Delay the coordinator is asked to wait before re-assigning a job whose
/// hoster link is confirmed unavailable (e.g. AllDebrid `LINK_DOWN` after
/// `link/unlock`): a dead link reported twice, hours apart, is dead.
pub const UNAVAILABLE_RETRY_SECS: u64 = 6 * 60 * 60;

#[derive(Debug, thiserror::Error)]
pub enum CoordError {
    #[error("coordinator URL must use HTTPS (plain HTTP is only accepted for localhost)")]
    Insecure,
    #[error("invalid coordinator URL")]
    BadUrl,
    #[error("coordinator rejected the credentials (token revoked or invalid)")]
    Unauthorized,
    #[error("coordinator error: {0}")]
    Http(String),
    #[error("not joined to a coordinator")]
    NotJoined,
    #[error("consent is required to join a coordinator")]
    NoConsent,
}

fn validate_url(raw: &str) -> Result<url::Url, CoordError> {
    let u = url::Url::parse(raw.trim()).map_err(|_| CoordError::BadUrl)?;
    if !u.username().is_empty() || u.password().is_some() || u.host_str().is_none() {
        return Err(CoordError::BadUrl);
    }
    let loopback = matches!(
        u.host_str(),
        Some("localhost") | Some("127.0.0.1") | Some("[::1]")
    );
    match u.scheme() {
        "https" => Ok(u),
        "http" if loopback => Ok(u),
        _ => Err(CoordError::Insecure),
    }
}

pub struct CoordinatorClient {
    http: reqwest::Client,
    /// Swappable so a running loop can follow a change of address.
    base: std::sync::RwLock<String>,
    token: Secret,
    #[cfg(test)]
    complete_gate: Option<Arc<tests::CompleteGate>>,
}

impl CoordinatorClient {
    fn base(&self) -> String {
        self.base.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Switches to another address of the same coordinator; requests already
    /// sent finish against the old one.
    pub fn set_base(&self, raw: &str) -> Result<(), CoordError> {
        let u = validate_url(raw)?;
        *self.base.write().unwrap_or_else(|e| e.into_inner()) =
            u.as_str().trim_end_matches('/').to_string();
        Ok(())
    }

    pub fn new(base: &str, token: Secret) -> Result<Self, CoordError> {
        let u = validate_url(base)?;
        reborn_core::tls::install_default_provider();
        let tls =
            reborn_core::tls::client_config(None).map_err(|e| CoordError::Http(e.to_string()))?;
        let http = reqwest::Client::builder()
            .user_agent(reborn_providers::http::USER_AGENT)
            .tls_backend_preconfigured(Arc::unwrap_or_clone(tls))
            .https_only(u.scheme() == "https")
            // A coordinator is usually on the user's LAN/home server: private
            // addresses are allowed here, but redirects are not followed.
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(15))
            .timeout(Duration::from_secs(120))
            .build()
            .map_err(|e| CoordError::Http(e.to_string()))?;
        Ok(Self {
            http,
            base: std::sync::RwLock::new(u.as_str().trim_end_matches('/').to_string()),
            token,
            #[cfg(test)]
            complete_gate: None,
        })
    }

    async fn post<B: serde::Serialize, R: serde::de::DeserializeOwned>(
        &self,
        path: &str,
        body: &B,
        auth: bool,
    ) -> Result<Option<R>, CoordError> {
        let mut req = self
            .http
            .post(format!("{}/api/v1/worker/{path}", self.base()))
            .json(body);
        if auth {
            req = req.bearer_auth(self.token.expose());
        }
        let r = req
            .send()
            .await
            .map_err(|e| CoordError::Http(reborn_core::redact(&e.without_url().to_string())))?;
        match r.status().as_u16() {
            200 => r
                .json()
                .await
                .map(Some)
                .map_err(|_| CoordError::Http("invalid coordinator response".into())),
            204 => Ok(None),
            401 | 403 => Err(CoordError::Unauthorized),
            s => Err(CoordError::Http(format!("HTTP {s}"))),
        }
    }

    pub async fn status(
        &self,
        status: proto::WorkerStatus,
        detail: Option<String>,
    ) -> Result<(), CoordError> {
        self.post::<_, serde_json::Value>("status", &proto::StatusRequest { status, detail }, true)
            .await
            .map(|_| ())
    }

    /// Aggregate network figures (queue, active collaborators, today's totals).
    pub(crate) async fn replica_poll(
        &self,
        req: &proto::ReplicaPoll,
    ) -> Result<proto::ReplicaPollResponse, CoordError> {
        self.post("replica/poll", req, true)
            .await?
            .ok_or_else(|| CoordError::Http("no replica poll response".into()))
    }

    pub(crate) async fn replica_report(
        &self,
        req: &proto::ReplicaReport,
    ) -> Result<(), CoordError> {
        self.post::<_, serde_json::Value>("replica/report", req, true)
            .await
            .map(|_| ())
    }

    pub async fn overview(&self) -> Result<proto::NetworkOverview, CoordError> {
        let r = self
            .http
            .get(format!("{}/api/v1/worker/overview", self.base()))
            .bearer_auth(self.token.expose())
            .timeout(Duration::from_secs(30))
            .send()
            .await
            .map_err(|e| CoordError::Http(reborn_core::redact(&e.without_url().to_string())))?;
        match r.status().as_u16() {
            200 => r
                .json()
                .await
                .map_err(|_| CoordError::Http("invalid coordinator response".into())),
            401 | 403 => Err(CoordError::Unauthorized),
            // Older coordinators do not have this endpoint.
            s => Err(CoordError::Http(format!("HTTP {s}"))),
        }
    }

    /// Shares the nick shown to other collaborators (`None` = anonymous).
    pub async fn set_profile(&self, nick: Option<&str>) -> Result<(), CoordError> {
        self.post::<_, serde_json::Value>(
            "profile",
            &proto::ProfileRequest {
                nick: nick.map(str::to_string),
            },
            true,
        )
        .await
        .map(|_| ())
    }

    /// Collaborators, ranking and catalog progress shown on Home.
    /// `Ok(None)`: the coordinator is older and does not offer it.
    pub async fn community(&self) -> Result<Option<proto::CommunityOverview>, CoordError> {
        let r = self
            .http
            .get(format!("{}/api/v1/worker/community", self.base()))
            .bearer_auth(self.token.expose())
            .timeout(Duration::from_secs(30))
            .send()
            .await
            .map_err(|e| CoordError::Http(reborn_core::redact(&e.without_url().to_string())))?;
        match r.status().as_u16() {
            200 => r
                .json()
                .await
                .map(Some)
                .map_err(|_| CoordError::Http("invalid coordinator response".into())),
            404 => Ok(None),
            401 | 403 => Err(CoordError::Unauthorized),
            s => Err(CoordError::Http(format!("HTTP {s}"))),
        }
    }

    /// Asks for a job this worker can fetch: NZBs and/or hoster links.
    /// With `prefetch` the worker asks for a second assignment to prepare
    /// while it finishes the current one; coordinators that do not know the
    /// field answer Empty when busy.
    pub async fn claim(
        &self,
        nzb: bool,
        hoster: bool,
        prefetch: bool,
        source_account: Option<String>,
    ) -> Result<proto::ClaimResponse, CoordError> {
        self.post(
            "claim",
            &proto::ClaimRequest {
                protocol_version: proto::PROTOCOL_VERSION,
                supports_nzb_source: nzb,
                supports_hoster_source: hoster,
                supports_replica_generation: true,
                prefetch,
                source_account,
            },
            true,
        )
        .await?
        .ok_or_else(|| CoordError::Http("empty claim response".into()))
    }

    /// Heartbeat with an explicit deadline (shorter than the remaining lease).
    pub async fn heartbeat_within(
        &self,
        req: &proto::HeartbeatRequest,
        timeout: Duration,
    ) -> Result<proto::HeartbeatResponse, CoordError> {
        match tokio::time::timeout(timeout, self.heartbeat(req)).await {
            Ok(r) => r,
            Err(_) => Err(CoordError::Http("heartbeat timed out".into())),
        }
    }

    pub async fn check_duplicate(
        &self,
        req: &proto::DuplicateCheckRequest,
    ) -> Result<Option<proto::DuplicateCheckResponse>, CoordError> {
        self.check_duplicate_request(req, false).await
    }

    pub(crate) async fn check_local_duplicate(
        &self,
        req: &proto::LocalDuplicateCheckRequest,
    ) -> Result<Option<proto::DuplicateCheckResponse>, CoordError> {
        self.check_duplicate_request(req, true).await
    }

    async fn check_duplicate_request(
        &self,
        req: &impl serde::Serialize,
        local: bool,
    ) -> Result<Option<proto::DuplicateCheckResponse>, CoordError> {
        let r = self
            .http
            .post(format!("{}/api/v1/worker/check-duplicate", self.base()))
            .bearer_auth(self.token.expose())
            .timeout(Duration::from_secs(15))
            .json(req)
            .send()
            .await
            .map_err(|e| CoordError::Http(reborn_core::redact(&e.without_url().to_string())))?;
        match r.status().as_u16() {
            200 => r
                .json()
                .await
                .map(Some)
                .map_err(|_| CoordError::Http("invalid coordinator response".into())),
            // Older coordinator without pre-upload dedup endpoint.
            404 => Ok(None),
            // Older coordinators with dedup only accept assignment requests.
            422 if local => Ok(None),
            401 | 403 => Err(CoordError::Unauthorized),
            s => Err(CoordError::Http(format!("HTTP {s}"))),
        }
    }

    pub(crate) async fn publish_local(
        &self,
        req: &proto::LocalPublicationRequest,
    ) -> Result<bool, CoordError> {
        let response = self
            .http
            .post(format!("{}/api/v1/worker/local-publication", self.base()))
            .bearer_auth(self.token.expose())
            .json(req)
            .send()
            .await
            .map_err(|e| CoordError::Http(reborn_core::redact(&e.without_url().to_string())))?;
        match response.status().as_u16() {
            204 => Ok(true),
            404 => Ok(false),
            401 | 403 => Err(CoordError::Unauthorized),
            status => Err(CoordError::Http(format!("HTTP {status}"))),
        }
    }

    pub(crate) fn still_authorized(&self, ctx: &WorkerContext) -> bool {
        ctx.secrets
            .get(names::COORDINATOR_TOKEN)
            .ok()
            .flatten()
            .is_some_and(|token| token.expose() == self.token.expose())
    }

    pub async fn heartbeat(
        &self,
        req: &proto::HeartbeatRequest,
    ) -> Result<proto::HeartbeatResponse, CoordError> {
        self.post("heartbeat", req, true)
            .await?
            .ok_or_else(|| CoordError::Http("empty heartbeat response".into()))
    }

    pub async fn complete(&self, req: &proto::CompleteRequest) -> Result<(), CoordError> {
        #[cfg(test)]
        if let Some(gate) = &self.complete_gate {
            gate.hold_first().await;
        }
        self.post::<_, serde_json::Value>("complete", req, true)
            .await
            .map(|_| ())
    }

    pub async fn fail(&self, req: &proto::FailRequest) -> Result<(), CoordError> {
        self.post::<_, serde_json::Value>("fail", req, true)
            .await
            .map(|_| ())
    }
}

/// Registers this worker with an enrollment token. Requires explicit consent.
pub async fn join(
    ctx: &mut WorkerContext,
    url: &str,
    enrollment: &Secret,
    worker_name: &str,
    consent: bool,
) -> Result<String, WorkerError> {
    let resp = register(url, enrollment, worker_name, consent).await?;
    let token = Secret::new(resp.worker_token);
    ctx.secrets
        .set(names::COORDINATOR_TOKEN, &token)
        .map_err(|e| recovery_error(&resp.worker_id, &token, e))?;
    set_joined_config(ctx, url, Some(resp.worker_id.clone()));
    Ok(resp.worker_id)
}

/// Registers and writes the worker token to a private file for headless use.
pub async fn join_to_token_file(
    ctx: &mut WorkerContext,
    url: &str,
    enrollment: &Secret,
    worker_name: &str,
    consent: bool,
    path: &Path,
    force: bool,
) -> Result<String, WorkerError> {
    if !consent {
        return Err(WorkerError::Other(CoordError::NoConsent.to_string()));
    }
    let reservation = TokenReservation::open(path, force)?;
    let resp = register(url, enrollment, worker_name, consent).await?;
    let token = Secret::new(resp.worker_token);
    reservation
        .persist(path, &token)
        .map_err(|e| recovery_error(&resp.worker_id, &token, e))?;
    set_joined_config(ctx, url, Some(resp.worker_id.clone()));
    Ok(resp.worker_id)
}

async fn register(
    url: &str,
    enrollment: &Secret,
    worker_name: &str,
    consent: bool,
) -> Result<proto::RegisterResponse, WorkerError> {
    if !consent {
        return Err(WorkerError::Other(CoordError::NoConsent.to_string()));
    }
    let client = CoordinatorClient::new(url, Secret::new(""))
        .map_err(|e| WorkerError::Other(e.to_string()))?;
    client
        .post(
            "register",
            &proto::RegisterRequest {
                protocol_version: proto::PROTOCOL_VERSION,
                enrollment_token: enrollment.expose().to_string(),
                worker_name: worker_name.to_string(),
                platform: format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH),
                app_version: env!("CARGO_PKG_VERSION").into(),
            },
            false,
        )
        .await
        .map_err(|e| WorkerError::Other(e.to_string()))?
        .ok_or_else(|| WorkerError::Other("empty registration response".into()))
}

/// Activates a provisioned worker token after verifying it with the coordinator.
pub async fn join_with_worker_token(
    ctx: &mut WorkerContext,
    url: &str,
    token: Secret,
    consent: bool,
) -> Result<(), WorkerError> {
    if !consent {
        return Err(WorkerError::Other(CoordError::NoConsent.to_string()));
    }
    let client =
        CoordinatorClient::new(url, token).map_err(|e| WorkerError::Other(e.to_string()))?;
    client
        .overview()
        .await
        .map_err(|e| WorkerError::Other(e.to_string()))?;
    set_joined_config(ctx, url, None);
    Ok(())
}

/// Points an already joined worker at another address of the same
/// coordinator (e.g. after a domain change), keeping its worker token.
///
/// The token is verified against the new address first: only the coordinator
/// that issued it accepts it, so a typo or another coordinator is rejected and
/// the current configuration is left untouched.
pub async fn change_url(ctx: &mut WorkerContext, url: &str) -> Result<(), WorkerError> {
    let c = &ctx.config.coordinator;
    if !c.enabled || c.url.is_none() {
        return Err(WorkerError::Other(CoordError::NotJoined.to_string()));
    }
    let token = ctx.secrets.get(names::COORDINATOR_TOKEN)?.ok_or_else(|| {
        WorkerError::Other(
            "coordinator worker token missing; set REBORN_COORDINATOR_TOKEN_FILE to a file containing your worker token".into(),
        )
    })?;
    let client =
        CoordinatorClient::new(url, token).map_err(|e| WorkerError::Other(e.to_string()))?;
    client
        .overview()
        .await
        .map_err(|e| WorkerError::Other(e.to_string()))?;
    ctx.config.coordinator.url = Some(url.trim().to_string());
    Ok(())
}

fn set_joined_config(ctx: &mut WorkerContext, url: &str, worker_id: Option<String>) {
    ctx.config.coordinator.enabled = true;
    ctx.config.coordinator.url = Some(url.trim().to_string());
    ctx.config.coordinator.worker_id = worker_id;
    ctx.config.coordinator.consent_at = Some(reborn_core::now_unix());
}

fn recovery_error(worker_id: &str, token: &Secret, error: impl std::fmt::Display) -> WorkerError {
    let redact = |value: &str| {
        let value = if token.is_empty() {
            value.to_owned()
        } else {
            value.replace(token.expose(), "[REDACTED]")
        };
        reborn_core::redact(&value)
    };
    let worker_id = redact(worker_id);
    let error = redact(&error.to_string());
    WorkerError::Other(format!(
        "could not save the credential for registered worker {worker_id}: {error}. The enrollment token was spent; request a new enrollment token and revoke this worker in the coordinator panel."
    ))
}

struct TokenReservation {
    path: PathBuf,
    file: Option<fs::File>,
    committed: bool,
}

impl TokenReservation {
    fn open(path: &Path, force: bool) -> Result<Self, WorkerError> {
        if force {
            match fs::symlink_metadata(path) {
                Ok(meta) if !meta.is_file() => {
                    return Err(WorkerError::Other(format!(
                        "coordinator token destination {} must be a regular file",
                        path.display()
                    )));
                }
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
        }
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        // Reserve storage before spending the enrollment token. When replacing
        // a credential, keep it in place until the new token is fully written.
        let write_path = if force {
            path.with_extension("token.pending")
        } else {
            path.to_path_buf()
        };
        let file = open_private(&write_path).map_err(|e| {
            let detail = match (e.kind(), force) {
                (io::ErrorKind::AlreadyExists, false) => {
                    "already exists (use --force to replace it)".into()
                }
                _ => e.to_string(),
            };
            WorkerError::Other(format!(
                "cannot create coordinator token file {}: {detail}",
                write_path.display()
            ))
        })?;
        Ok(Self {
            path: write_path,
            file: Some(file),
            committed: false,
        })
    }

    fn persist(mut self, destination: &Path, token: &Secret) -> io::Result<()> {
        let mut file = self.file.take().expect("token reservation is open");
        file.write_all(token.expose().as_bytes())?;
        file.sync_all()?;
        drop(file);
        if self.path != destination {
            fs::rename(&self.path, destination)?;
        }
        self.committed = true;
        Ok(())
    }
}

impl Drop for TokenReservation {
    fn drop(&mut self) {
        drop(self.file.take());
        if !self.committed {
            let _ = fs::remove_file(&self.path);
        }
    }
}

fn open_private(path: &Path) -> std::io::Result<fs::File> {
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts.open(path)
}

/// Sends the nick the user chose ([`RuntimeStatus::want_nick`]) unless the
/// coordinator already has it for this worker: on first contact, after a
/// change, or after joining another coordinator. Nothing is sent otherwise.
pub async fn sync_nick(
    client: &CoordinatorClient,
    status: &crate::status::RuntimeStatus,
    worker_id: &str,
) -> Result<(), CoordError> {
    let Some(nick) = status.nick_to_send(worker_id) else {
        return Ok(());
    };
    client.set_profile(nick.as_deref()).await?;
    status.nick_sent(worker_id, nick);
    Ok(())
}

/// Provisioned workers without a locally stored ID use the coordinator URL
/// to scope the nick cache. Authentication still identifies them by token.
pub(crate) fn nick_identity(config: &crate::config::CoordinatorSettings) -> Option<&str> {
    config.worker_id.as_deref().or(config.url.as_deref())
}

/// Leaves coordinated mode: forgets the token and disables the mode.
pub fn leave(ctx: &mut WorkerContext) -> Result<(), WorkerError> {
    ctx.secrets.delete(names::COORDINATOR_TOKEN)?;
    ctx.config.coordinator = Default::default();
    Ok(())
}

pub fn client_for(ctx: &WorkerContext) -> Result<CoordinatorClient, WorkerError> {
    let c = &ctx.config.coordinator;
    let url = c
        .url
        .as_deref()
        .filter(|_| c.enabled)
        .ok_or_else(|| WorkerError::Other(CoordError::NotJoined.to_string()))?;
    let token = ctx
        .secrets
        .get(names::COORDINATOR_TOKEN)?
        .ok_or_else(|| WorkerError::Other("coordinator worker token missing; set REBORN_COORDINATOR_TOKEN_FILE to a file containing your worker token".into()))?;
    CoordinatorClient::new(url, token).map_err(|e| WorkerError::Other(e.to_string()))
}

fn status_of(a: &Availability) -> proto::WorkerStatus {
    match a {
        Availability::Available => proto::WorkerStatus::Available,
        Availability::Resting { .. } => proto::WorkerStatus::Resting,
        Availability::Paused => proto::WorkerStatus::Paused,
        Availability::OutsideSchedule { .. } => proto::WorkerStatus::OutsideSchedule,
        Availability::QuotaReached { .. } | Availability::UploadCapReached { .. } => {
            proto::WorkerStatus::QuotaReached
        }
    }
}

/// Applies coordinator recommendations without ever exceeding local limits.
fn apply_recommended(ctx: &WorkerContext, rec: &proto::RecommendedLimits) {
    let local = &ctx.config.limits;
    let d = rec
        .max_download_bytes_per_sec
        .map(ByteRate)
        .unwrap_or(ByteRate::UNLIMITED);
    let u = rec
        .max_upload_bytes_per_sec
        .map(ByteRate)
        .unwrap_or(ByteRate::UNLIMITED);
    ctx.limits.download.set_rate(local.download.min_limit(d));
    ctx.limits.upload.set_rate(local.upload.min_limit(u));
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoopExit {
    Stopped,
}

/// Tunables (tests shorten them).
#[derive(Debug, Clone, Copy)]
pub struct LoopTiming {
    pub idle_poll: Duration,
    pub max_idle_poll: Duration,
    pub min_heartbeat: Duration,
    /// How often the network figures are refreshed.
    pub overview_poll: Duration,
}

impl Default for LoopTiming {
    fn default() -> Self {
        Self {
            idle_poll: Duration::from_secs(30),
            max_idle_poll: Duration::from_secs(300),
            min_heartbeat: Duration::from_secs(10),
            overview_poll: Duration::from_secs(60),
        }
    }
}

async fn sleep_or_stop(d: Duration, stop: &CancellationToken) -> bool {
    tokio::select! {
        _ = tokio::time::sleep(d) => false,
        _ = stop.cancelled() => true,
    }
}

/// Coordination hooks between the worker pull loop and the background
/// auto-updater:
/// - `ready`: raised by the updater once a verified update is staged; the loop
///   will not claim new jobs while `ready` is set.
/// - `parked`: raised by the loop ONLY while parked safely outside any active
///   claim, transfer, or complete/fail submission, so the updater never
///   restarts mid-claim or before a finished NZB is reported.
/// - `wake`: notified when the coordinator advertises a newly seen newer or
///   required version.
#[derive(Clone, Default)]
pub struct UpdateHooks {
    pub ready: Option<Arc<AtomicBool>>,
    pub parked: Option<Arc<AtomicBool>>,
    pub wake: Option<Arc<tokio::sync::Notify>>,
}

impl UpdateHooks {
    fn is_ready(&self) -> bool {
        self.ready
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::Acquire))
    }
}

struct ParkGuard(Option<Arc<AtomicBool>>);

impl ParkGuard {
    fn enter(flag: &Option<Arc<AtomicBool>>) -> Self {
        if let Some(f) = flag {
            f.store(true, Ordering::Release);
        }
        Self(flag.clone())
    }
}

impl Drop for ParkGuard {
    fn drop(&mut self) {
        if let Some(f) = &self.0 {
            f.store(false, Ordering::Release);
        }
    }
}

/// The pull loop. Returns when `stop` is cancelled, or with an error when
/// the account (AllDebrid/Usenet) or the coordinator token has a problem.
pub async fn run_loop(
    ctx: Arc<WorkerContext>,
    client: Arc<CoordinatorClient>,
    stop: CancellationToken,
    timing: LoopTiming,
    current: Option<Arc<tokio::sync::Mutex<Option<Arc<RunObserver>>>>>,
) -> Result<LoopExit, WorkerError> {
    run_loop_with_updates(ctx, client, stop, timing, current, UpdateHooks::default()).await
}

/// Like [`run_loop`], wired to the background auto-updater.
pub async fn run_loop_with_updates(
    ctx: Arc<WorkerContext>,
    client: Arc<CoordinatorClient>,
    stop: CancellationToken,
    timing: LoopTiming,
    current: Option<Arc<tokio::sync::Mutex<Option<Arc<RunObserver>>>>>,
    updates: UpdateHooks,
) -> Result<LoopExit, WorkerError> {
    ctx.status.want_nick(ctx.config.nick.clone());
    let poller = spawn_overview_poller(
        Arc::clone(&client),
        Arc::clone(&ctx.status),
        nick_identity(&ctx.config.coordinator).map(str::to_owned),
        timing.overview_poll,
        updates.wake.clone(),
    );
    let (replica_ctx, replica_client, replica_stop) = (ctx.clone(), client.clone(), stop.clone());
    let _replica = AbortOnDrop(tokio::spawn(async move {
        crate::replica::run(&replica_ctx, &replica_client, &replica_stop).await;
    }));
    let _poller = AbortOnDrop(poller);
    let _retention = AbortOnDrop(crate::retention::spawn(&ctx, &stop));
    let mut last_claim_woken: Option<String> = None;
    // Assignment claimed with `prefetch: true` and resolved in the
    // background while the previous job finishes uploading.
    let mut prefetched: Option<Prefetched> = None;
    let completions = Arc::new(Completions::new());
    let exit = run_inner(
        ctx,
        client,
        stop,
        timing,
        current,
        updates,
        Arc::clone(&completions),
        &mut last_claim_woken,
        &mut prefetched,
    )
    .await;
    // Error exits (revoked credentials, account problems) still deliver the
    // results already produced.
    completions.wait_idle(Some(Duration::from_secs(60))).await;
    exit
}

/// State for one job claimed with `prefetch: true` and resolved in the
/// background while the previous job finishes uploading.
struct Prefetched {
    assignment: proto::Assignment,
    /// Last confirmed lease deadline, carried over to the run.
    lease: LeaseClock,
    /// `None` for NZB-index links (resolved through Usenet at run time).
    resolved: Option<reborn_providers::ResolvedLink>,
    resolved_at: std::time::Instant,
    accepts_par2: bool,
    /// Keeps the lease alive until the job starts; dropping the prefetch
    /// stops the renewals, so they never outlive it.
    heartbeats: AbortOnDrop,
    stop_reason: Arc<std::sync::Mutex<Option<proto::StopReason>>>,
    control: TransferControl,
}

/// One job that has handed off the foreground and still owns its assignment.
struct Tail {
    task: tokio::task::JoinHandle<Result<bool, WorkerError>>,
    finished: CancellationToken,
    observer: Arc<RunObserver>,
}

impl Tail {
    fn spawn(
        observer: &Arc<RunObserver>,
        run: impl Future<Output = Result<Option<oneshot::Receiver<()>>, WorkerError>> + Send + 'static,
    ) -> Self {
        let finished = CancellationToken::new();
        let signal_done = finished.clone().drop_guard();
        let task = tokio::spawn(async move {
            let _signal_done = signal_done;
            Ok(match run.await? {
                Some(delivered) => delivered.await.is_ok(),
                None => false,
            })
        });
        Self {
            task,
            finished,
            observer: Arc::clone(observer),
        }
    }
}

/// Await by reference so cancellation of a select arm leaves the task tracked.
async fn drain_tail(tail: &mut Option<Tail>) -> Result<bool, WorkerError> {
    let Some(t) = tail.as_mut() else {
        return Ok(true);
    };
    let result = (&mut t.task).await;
    tail.take();
    result.map_err(|e| WorkerError::Other(format!("job tail failed: {e}")))?
}

/// Hands a prepared-but-unstarted assignment back to the queue (the worker
/// is stopping, parking or paused) so it does not sit leased until expiry.
async fn release_prefetched(client: &CoordinatorClient, prefetched: &mut Option<Prefetched>) {
    if let Some(p) = prefetched.take() {
        // Stop renewing before handing it back.
        drop(p.heartbeats);
        release_assignment(client, &p.assignment).await;
    }
}

/// Requeues an assignment that never started, without spending an attempt.
async fn release_assignment(client: &CoordinatorClient, a: &proto::Assignment) {
    tracing::info!(job = %a.job_id, "releasing prepared assignment");
    let _ = client
        .fail(&proto::FailRequest {
            assignment_id: a.assignment_id.clone(),
            lease_token: a.lease_token.clone(),
            error: "released before start: worker not available".into(),
            retryable: true,
            retry_after_secs: None,
            source_account: None,
            release: true,
        })
        .await;
}

/// The coordinator's view of a failed run: whether it may be retried and,
/// for a hoster link confirmed down, how long to wait first.
fn fail_request(ctx: &WorkerContext, a: &proto::Assignment, e: &WorkerError) -> proto::FailRequest {
    // Account/credential issues belong to this worker, not to the shared job:
    // release it as retryable so another healthy worker can pick it up while
    // this worker stops itself with ProviderRestricted.
    let retryable = !e.is_permanent();
    // A confirmed dead hoster link is retried hours later, not immediately:
    // asking again now just burns the worker's time. Expired AllDebrid
    // generation/delayed ids share the class but only need a fresh resolve,
    // so they keep the immediate retry.
    // Only hoster links: an NZB index answering "unavailable" (e.g. 403) is
    // not a dead hoster link. The link may also die mid-transfer, when a
    // download URL is unlocked again.
    let unavailable = match e {
        WorkerError::Source(SourceError::Unavailable(m))
        | WorkerError::Transfer(TransferError::Source(SourceError::Unavailable(m))) => Some(m),
        _ => None,
    };
    let retry_after_secs = unavailable
        .filter(|m| !m.starts_with("DELAYED_INVALID_ID") && !m.starts_with("STREAM_INVALID_GEN_ID"))
        .filter(|_| !crate::runner::is_nzb_index_link(&a.link))
        .map(|_| UNAVAILABLE_RETRY_SECS);
    proto::FailRequest {
        assignment_id: a.assignment_id.clone(),
        lease_token: a.lease_token.clone(),
        error: reborn_core::redact(&e.to_string()),
        retryable,
        retry_after_secs,
        source_account: retry_after_secs.and_then(|_| ctx.source_account()),
        release: false,
    }
}

/// How long a resolved link may sit unused before it must be resolved again
/// (AllDebrid unlocks expire).
const MAX_PREFETCH_AGE: Duration = Duration::from_secs(10 * 60);

#[allow(clippy::too_many_arguments)]
async fn run_inner(
    ctx: Arc<WorkerContext>,
    client: Arc<CoordinatorClient>,
    stop: CancellationToken,
    timing: LoopTiming,
    current: Option<Arc<tokio::sync::Mutex<Option<Arc<RunObserver>>>>>,
    updates: UpdateHooks,
    completions: Arc<Completions>,
    last_claim_woken: &mut Option<String>,
    prefetched: &mut Option<Prefetched>,
) -> Result<LoopExit, WorkerError> {
    let to_err = |e: CoordError| WorkerError::Other(e.to_string());
    let can_upload = ctx.config.active_profile().is_some();
    let mut prev_tail = None;
    loop {
        if stop.is_cancelled() {
            release_prefetched(&client, prefetched).await;
            let tail_result = drain_tail(&mut prev_tail).await;
            ctx.nntp_pool.close_all().await;
            completions.wait_idle(Some(Duration::from_secs(60))).await;
            tail_result?;
            let _ = client
                .status(proto::WorkerStatus::Paused, Some("worker stopped".into()))
                .await;
            return Ok(LoopExit::Stopped);
        }
        if updates.is_ready() {
            // A verified update is staged: park safely without claiming
            // another job so the updater restarts immediately (results
            // already produced are delivered first).
            release_prefetched(&client, prefetched).await;
            let tail_result = drain_tail(&mut prev_tail).await;
            completions.wait_idle(None).await;
            ctx.nntp_pool.close_all().await;
            tail_result?;
            let _parked = ParkGuard::enter(&updates.parked);
            sleep_or_stop(Duration::from_secs(1), &stop).await;
            continue;
        }
        if !can_upload {
            // Keep the replica loop available without leasing any upload jobs.
            let _ = client
                .status(
                    proto::WorkerStatus::Paused,
                    Some("no enabled Usenet upload account".into()),
                )
                .await;
            let _parked = ParkGuard::enter(&updates.parked);
            sleep_or_stop(timing.idle_poll, &stop).await;
            continue;
        }
        let avail = ctx.availability().await;
        if stop.is_cancelled() || updates.is_ready() {
            continue;
        }
        if !avail.is_available() {
            release_prefetched(&client, prefetched).await;
            let tail_result = drain_tail(&mut prev_tail).await;
            // Parking tells the updater a restart is safe: deliver results
            // still in flight first.
            completions.wait_idle(None).await;
            ctx.nntp_pool.close_all().await;
            tail_result?;
            let _ = client.status(status_of(&avail), None).await;
            let _parked = ParkGuard::enter(&updates.parked);
            sleep_or_stop(timing.idle_poll, &stop).await;
            continue;
        }
        // A prefetched assignment (claimed with `prefetch: true` and already
        // resolved while the previous job uploaded) runs directly — no new
        // claim round-trip, which is the whole point of the pipeline.
        if let Some(p) = prefetched.take() {
            let Prefetched {
                assignment,
                lease,
                resolved,
                resolved_at,
                accepts_par2,
                heartbeats,
                stop_reason,
                control,
            } = p;
            // The run's own heartbeats take over (with live progress); the
            // prefetch's kept the lease until now.
            drop(heartbeats);
            let age = resolved_at.elapsed();
            let resolved = if age >= MAX_PREFETCH_AGE {
                tracing::info!(job = %assignment.job_id, age = ?age, "prefetched link too old; resolving again");
                None
            } else {
                tracing::info!(job = %assignment.job_id, age = ?age, "starting prefetched assignment");
                resolved
            };
            *prefetched = run_one(
                &ctx,
                &client,
                assignment,
                lease,
                resolved,
                control,
                stop_reason,
                accepts_par2,
                timing,
                &stop,
                &current,
                &completions,
                &updates,
                &mut prev_tail,
            )
            .await?;
            continue;
        }
        // A plain claim while the previous result is still being submitted
        // would look like a restart to the coordinator (an active
        // assignment), so wait for pending submissions first. The pipelined
        // path (prefetch) never gets here between jobs.
        let tail_result = drain_tail(&mut prev_tail).await;
        completions.wait_idle(None).await;
        if let Err(e) = tail_result {
            ctx.nntp_pool.close_all().await;
            return Err(e);
        }
        // Availability may have changed while waiting for delivery.
        if !ctx.availability().await.is_available() || stop.is_cancelled() || updates.is_ready() {
            continue;
        }
        let (nzb, hoster) = ctx.source_capabilities();
        // The lease is granted after the request leaves: measure from here.
        let claim_sent = std::time::Instant::now();
        let claim = match client.claim(nzb, hoster, false, ctx.source_account()).await {
            Ok(c) => {
                ctx.status.coordinator_ok();
                c
            }
            Err(CoordError::Unauthorized) => {
                ctx.nntp_pool.close_all().await;
                ctx.status.record_error(
                    crate::status::ErrorKind::Coordinator,
                    &CoordError::Unauthorized.to_string(),
                    false,
                );
                *prefetched = None;
                return Err(to_err(CoordError::Unauthorized));
            }
            Err(e) => {
                ctx.nntp_pool.close_all().await;
                tracing::warn!(error = %e, "coordinator unreachable");
                ctx.status.coordinator_failed();
                ctx.status.record_error(
                    crate::status::ErrorKind::Coordinator,
                    &e.to_string(),
                    true,
                );
                let _parked = ParkGuard::enter(&updates.parked);
                sleep_or_stop(timing.idle_poll, &stop).await;
                continue;
            }
        };
        if claim.update_required {
            ctx.status
                .set_update_required(claim.min_worker_version.clone());
            let wake_key = claim
                .min_worker_version
                .clone()
                .unwrap_or_else(|| "required".into());
            if last_claim_woken.as_deref() != Some(wake_key.as_str()) {
                *last_claim_woken = Some(wake_key);
                if let Some(wake) = &updates.wake {
                    wake.notify_one();
                }
            }
            tracing::warn!(
                min_version = ?claim.min_worker_version,
                current = crate::status::APP_VERSION,
                "coordinator requires a newer worker version before assigning jobs"
            );
        } else {
            ctx.status.set_update_required(None);
            *last_claim_woken = None;
        }
        apply_recommended(&ctx, &claim.recommended_limits);
        let Some(a) = claim.assignment else {
            ctx.nntp_pool.close_all().await;
            let wait = Duration::from_secs(claim.retry_after_secs)
                .clamp(timing.idle_poll, timing.max_idle_poll);
            let _parked = ParkGuard::enter(&updates.parked);
            sleep_or_stop(wait, &stop).await;
            continue;
        };
        tracing::info!(job = %a.job_id, attempt = a.attempt, "assignment received");
        let lease = lease_clock(&a, claim_sent);
        *prefetched = run_one(
            &ctx,
            &client,
            a,
            lease,
            None,
            TransferControl::new(),
            Arc::new(std::sync::Mutex::new(None::<proto::StopReason>)),
            claim.accepts_par2_companions,
            timing,
            &stop,
            &current,
            &completions,
            &updates,
            &mut prev_tail,
        )
        .await?;
    }
}

/// Runs one foreground assignment, handing it off only after its last read
/// and once a compatible prefetched assignment can take the foreground.
#[allow(clippy::too_many_arguments)]
async fn run_one(
    ctx: &Arc<WorkerContext>,
    client: &Arc<CoordinatorClient>,
    a: proto::Assignment,
    lease: LeaseClock,
    pre_resolved: Option<reborn_providers::ResolvedLink>,
    control: TransferControl,
    stop_reason: Arc<Mutex<Option<proto::StopReason>>>,
    accepts_par2: bool,
    timing: LoopTiming,
    stop: &CancellationToken,
    current: &Option<Arc<tokio::sync::Mutex<Option<Arc<RunObserver>>>>>,
    completions: &Arc<Completions>,
    updates: &UpdateHooks,
    prev_tail: &mut Option<Tail>,
) -> Result<Option<Prefetched>, WorkerError> {
    let finalize = Arc::new(Notify::new());
    let read_done = Arc::new(Notify::new());
    let can_overlap = ctx.can_overlap(&a.link);
    let normalized = reborn_provider_alldebrid::normalize_link(&a.link);
    let observer = Arc::new(RunObserver {
        on_finalize: Some(notify_hook(&finalize)),
        on_tail: can_overlap.then(|| notify_hook(&read_done)),
        ..RunObserver::default()
    });
    if let Some(c) = current {
        *c.lock().await = Some(Arc::clone(&observer));
    }
    let lease_visible = Arc::new(Mutex::new(true));
    let heartbeats = AbortOnDrop(spawn_heartbeats(
        Arc::clone(client),
        a.clone(),
        lease,
        Arc::clone(&observer),
        control.clone(),
        Arc::clone(&stop_reason),
        timing,
        // Shutdown cancels the transfer below. Keep renewing while a
        // finished transfer is handing off or delivering its result.
        CancellationToken::new(),
        Arc::clone(&ctx.status),
        Some(Arc::clone(&lease_visible)),
    ));
    if ctx.config.par2.is_enabled() && !accepts_par2 {
        tracing::info!(
            job = %a.job_id,
            "coordinator does not advertise PAR2 companion support; disabling PAR2 for this assignment"
        );
    }
    let dup_checker: Arc<dyn crate::runner::DuplicateChecker> =
        Arc::new(CoordinatorDuplicateChecker {
            client: Arc::clone(client),
            job_id: a.job_id.clone(),
            assignment_id: a.assignment_id.clone(),
            lease_token: a.lease_token.clone(),
            control: control.clone(),
            stop_reason: Arc::clone(&stop_reason),
            completions: Arc::clone(completions),
            previous_tail: prev_tail
                .as_ref()
                .map(|t| (t.finished.clone(), Arc::clone(&t.observer))),
        });
    let pf_unneeded = stop.child_token();
    // Opening this latch requires a successful /complete response for the
    // previous tail. Until then the worker may still own two assignments.
    let claim_ready = CancellationToken::new();
    if prev_tail.is_none() {
        claim_ready.cancel();
    }
    let mut pf_task = {
        let client = Arc::clone(client);
        let ctx = Arc::clone(ctx);
        let stop = stop.clone();
        let pf_unneeded = pf_unneeded.clone();
        let claim_ready = claim_ready.clone();
        let updates = updates.clone();
        tokio::spawn(async move {
            tokio::select! {
                // Preserve prefetch when the transfer finishes just after
                // signaling and the coordinator has room for a claim.
                biased;
                _ = async { finalize.notified().await; claim_ready.cancelled().await; } => {}
                _ = pf_unneeded.cancelled() => return None,
            }
            // Once it starts, always await the task so a claimed assignment
            // is either handed to the foreground or explicitly released.
            prefetch_next(&ctx, &client, timing, &stop, &updates).await
        })
    };
    let mut run = {
        let ctx = Arc::clone(ctx);
        let client = Arc::clone(client);
        let observer = Arc::clone(&observer);
        let control = control.clone();
        let stop = stop.clone();
        let completions = Arc::clone(completions);
        let pf_unneeded = pf_unneeded.clone();
        Box::pin(async move {
            let generation = Some((a.job_id.as_str(), a.replica_generation));
            let result = {
                let transfer = async {
                    match pre_resolved {
                        Some(resolved) => {
                            ctx.run_prefetched(
                                &a.link,
                                &resolved,
                                &control,
                                Some(Arc::clone(&observer)),
                                5,
                                accepts_par2,
                                generation,
                                Some(dup_checker),
                            )
                            .await
                        }
                        None => {
                            ctx.run_link_with_options(
                                &a.link,
                                &control,
                                Some(Arc::clone(&observer)),
                                5,
                                accepts_par2,
                                generation,
                                Some(dup_checker),
                                true,
                            )
                            .await
                        }
                    }
                };
                tokio::pin!(transfer);
                tokio::select! {
                    biased;
                    _ = stop.cancelled() => {
                        control.cancel();
                        transfer.await
                    }
                    result = &mut transfer => result,
                }
            };
            pf_unneeded.cancel();
            finish_assignment(
                &ctx,
                &client,
                &a,
                result,
                &observer,
                &stop_reason,
                heartbeats,
                &completions,
                timing,
                &stop,
            )
            .await
        })
    };
    let mut reading_done = false;
    let mut pf_joined = false;
    let mut prefetched: Option<Prefetched> = None;
    let mut previous_error = None;
    let outcome = loop {
        if reading_done
            && prefetched.as_ref().is_some_and(|p| {
                // Identical links can share a checkpoint and export path.
                // Serialize them, and keep NZB downloads out of the posting gate.
                p.resolved.as_ref().is_some_and(|r| {
                    normalized
                        .as_ref()
                        .is_some_and(|link| *link != r.normalized_link)
                }) && ctx.can_overlap(&p.assignment.link)
            })
            && ctx.availability().await.is_available()
            && !control.is_cancelled()
            && !control.is_paused()
            && !stop.is_cancelled()
            && !updates.is_ready()
        {
            debug_assert!(prev_tail.is_none());
            *prev_tail = Some(Tail::spawn(&observer, run));
            break Ok(None);
        }
        tokio::select! {
            biased;
            result = &mut run => break result,
            _ = read_done.notified(), if !reading_done => reading_done = true,
            result = &mut pf_task, if !pf_joined => {
                prefetched = result.unwrap_or(None);
                pf_joined = true;
            }
            result = drain_tail(prev_tail), if prev_tail.is_some() => {
                match result {
                    Ok(true) => claim_ready.cancel(),
                    Ok(false) => pf_unneeded.cancel(),
                    Err(e) => {
                        previous_error = Some(e);
                        pf_unneeded.cancel();
                        control.cancel();
                    }
                }
            }
        }
    };
    {
        let mut visible = lease_visible.lock().unwrap();
        *visible = false;
        ctx.status.set_lease(None);
    }
    if let Some(c) = current {
        *c.lock().await = None;
    }
    if !pf_joined {
        prefetched = pf_task.await.unwrap_or(None);
    }
    match (previous_error, outcome) {
        (Some(e), _) | (None, Err(e)) => {
            release_prefetched(client, &mut prefetched).await;
            let _ = drain_tail(prev_tail).await;
            ctx.nntp_pool.close_all().await;
            return Err(e);
        }
        (None, Ok(delivery)) if prefetched.is_some() && prev_tail.is_none() => {
            // Even when the transfer stayed in the foreground, the next
            // prefetch must wait for this assignment's /complete response.
            *prev_tail = Some(Tail::spawn(&observer, async move { Ok(delivery) }));
        }
        _ => {}
    }
    Ok(prefetched)
}

fn notify_hook(notify: &Arc<Notify>) -> reborn_transfer::job::OnFinalize {
    let notify = Arc::clone(notify);
    Arc::new(move || notify.notify_one())
}

#[allow(clippy::too_many_arguments)]
async fn finish_assignment(
    ctx: &WorkerContext,
    client: &Arc<CoordinatorClient>,
    a: &proto::Assignment,
    result: Result<JobResult, WorkerError>,
    observer: &RunObserver,
    stop_reason: &Mutex<Option<proto::StopReason>>,
    heartbeats: AbortOnDrop,
    completions: &Completions,
    timing: LoopTiming,
    stop: &CancellationToken,
) -> Result<Option<oneshot::Receiver<()>>, WorkerError> {
    match result {
        Ok(r) => {
            let req = proto::CompleteRequest {
                assignment_id: a.assignment_id.clone(),
                lease_token: a.lease_token.clone(),
                nzb_xml: r.nzb_xml,
                files: r
                    .outcome
                    .files
                    .iter()
                    .map(|f| proto::CompletedFile {
                        original_name: f.record.original_name.clone(),
                        publish_name: f.record.publish_name.clone(),
                        size: f.record.size,
                        sha256: f.record.sha256.clone().unwrap_or_default(),
                        sample_hash: f.record.sample_hash.clone(),
                        original_path: f.record.original_path.clone(),
                        media_info: proto_media_info(f),
                    })
                    .collect(),
                source_id: observer.source_id.lock().unwrap().clone(),
                bytes_downloaded: observer.totals().bytes_downloaded,
                bytes_uploaded: observer.totals().bytes_uploaded,
                verification: None,
            };
            // The submission takes over the heartbeat until delivery.
            let delivered = completions
                .submit(
                    Arc::clone(client),
                    Completion {
                        request: req,
                        nzb_path: r.nzb_path,
                        store: ctx.store.clone(),
                        job_id: r.job_id,
                        heartbeats,
                    },
                    timing,
                    stop.clone(),
                )
                .await;
            Ok(Some(delivered))
        }
        Err(e) => {
            drop(heartbeats);
            let reason = *stop_reason.lock().unwrap();
            // A graceful stop cancelled the transfer mid-job: keep the lease
            // so the restarted worker reclaims (resumes) this assignment
            // instead of requeueing it for another worker. Lease expiry
            // requeues it if the worker never comes back. Any error while the
            // worker is stopping is a consequence of the stop (the transfer,
            // the download or the link resolution was cancelled).
            let stopped_by_shutdown = reason.is_none() && stop.is_cancelled();
            if reason.is_none() && !stopped_by_shutdown {
                let _ = client.fail(&fail_request(ctx, a, &e)).await;
            }
            if e.is_account_problem() {
                let _ = client
                    .status(
                        proto::WorkerStatus::ProviderRestricted,
                        Some(reborn_core::redact(&e.to_string())),
                    )
                    .await;
                Err(e)
            } else {
                if reason.is_none() && !stop.is_cancelled() {
                    tracing::warn!(error = %e, "job failed");
                }
                Ok(None)
            }
        }
    }
}

/// Claims (`prefetch: true`) and resolves the next assignment while the
/// current job uploads. Tries up to 10 distinct links per window so bursts of
/// dead (`LINK_DOWN`) links are filtered in parallel without stalling NNTP.
async fn prefetch_next(
    ctx: &Arc<WorkerContext>,
    client: &Arc<CoordinatorClient>,
    timing: LoopTiming,
    stop: &CancellationToken,
    updates: &UpdateHooks,
) -> Option<Prefetched> {
    for _ in 0..10 {
        if !ctx.availability().await.is_available() || stop.is_cancelled() || updates.is_ready() {
            return None;
        }
        let (nzb, hoster) = ctx.source_capabilities();
        let claim_sent = std::time::Instant::now();
        // Unreachable, busy or older coordinator (answers Empty): no
        // prefetch this time.
        let claim = client
            .claim(nzb, hoster, true, ctx.source_account())
            .await
            .ok()?;
        let a = claim.assignment?;
        tracing::info!(job = %a.job_id, attempt = a.attempt, "prefetching next assignment");
        let control = TransferControl::new();
        let stop_reason = Arc::new(std::sync::Mutex::new(None::<proto::StopReason>));
        let lease = lease_clock(&a, claim_sent);
        let heartbeats = AbortOnDrop(spawn_heartbeats(
            Arc::clone(client),
            a.clone(),
            Arc::clone(&lease),
            Arc::new(RunObserver::default()),
            control.clone(),
            Arc::clone(&stop_reason),
            timing,
            stop.clone(),
            Arc::clone(&ctx.status),
            None,
        ));
        // Fetch hoster metadata. NZB-index links need no preparation here.
        let resolved = tokio::select! {
            r = ctx.resolve_for_prefetch(&a.link, 5) => r,
            // Stopping: hand the job back without spending an attempt.
            _ = stop.cancelled() => {
                drop(heartbeats);
                release_assignment(client, &a).await;
                return None;
            }
        };
        match resolved {
            Ok(resolved) => {
                return Some(Prefetched {
                    assignment: a,
                    lease,
                    resolved,
                    resolved_at: std::time::Instant::now(),
                    accepts_par2: claim.accepts_par2_companions,
                    heartbeats,
                    stop_reason,
                    control,
                });
            }
            Err(e) if e.is_account_problem() => {
                // Our AllDebrid account is the problem, not the link: give the
                // job back untouched and let the inline run surface the error.
                drop(heartbeats);
                release_assignment(client, &a).await;
                return None;
            }
            Err(e) => {
                drop(heartbeats);
                tracing::warn!(job = %a.job_id, error = %e, "prefetched link failed to resolve");
                if client.fail(&fail_request(ctx, &a, &e)).await.is_err() {
                    return None;
                }
            }
        }
    }
    None
}

struct Completion {
    request: proto::CompleteRequest,
    nzb_path: PathBuf,
    store: reborn_transfer::CheckpointStore,
    job_id: String,
    heartbeats: AbortOnDrop,
}

/// Background submission of `complete` results so the run loop can claim the
/// next job immediately. Bounded: at most [`Completions::MAX_PENDING`]
/// submissions in flight; the caller waits for a slot when full. Nothing is
/// dropped silently: a failed submission after all retries keeps today's
/// "result kept locally" behavior (the NZB stays on disk).
struct Completions {
    pending: tokio::sync::Mutex<Vec<tokio::task::JoinHandle<()>>>,
    /// Semaphore bounds in-flight submissions (and thus memory retained by
    /// their requests).
    slots: std::sync::Arc<tokio::sync::Semaphore>,
    /// File sizes currently being submitted in the background: `is_duplicate`
    /// only needs to wait for in-flight completions when a new job has a
    /// matching byte size, avoiding a synchronous stall on every job.
    in_flight_sizes: Arc<Mutex<std::collections::HashMap<u64, usize>>>,
}

struct InFlightSizesGuard {
    map: Arc<Mutex<std::collections::HashMap<u64, usize>>>,
    sizes: Vec<u64>,
}

impl Drop for InFlightSizesGuard {
    fn drop(&mut self) {
        let mut map = self.map.lock().unwrap();
        for sz in &self.sizes {
            if let Some(n) = map.get_mut(sz) {
                if *n <= 1 {
                    map.remove(sz);
                } else {
                    *n -= 1;
                }
            }
        }
    }
}

impl Completions {
    /// At most this many `complete` submissions may run in the background.
    const MAX_PENDING: usize = 2;

    fn new() -> Self {
        Self {
            pending: tokio::sync::Mutex::new(Vec::new()),
            slots: std::sync::Arc::new(tokio::sync::Semaphore::new(Self::MAX_PENDING)),
            in_flight_sizes: Arc::new(Mutex::new(std::collections::HashMap::new())),
        }
    }

    fn has_size_overlap(&self, inputs: &[reborn_transfer::engine::FileInput]) -> bool {
        let map = self.in_flight_sizes.lock().unwrap();
        !map.is_empty() && inputs.iter().any(|f| map.contains_key(&f.size))
    }

    /// Submits `req` in the background with the same retry policy as the
    /// inline path. Waits when too many submissions are pending.
    async fn submit(
        &self,
        client: Arc<CoordinatorClient>,
        completion: Completion,
        timing: LoopTiming,
        stop: CancellationToken,
    ) -> oneshot::Receiver<()> {
        let slots = Arc::clone(&self.slots);
        let permit = slots.acquire_owned().await.expect("semaphore never closed");
        let sizes: Vec<u64> = completion.request.files.iter().map(|f| f.size).collect();
        {
            let mut map = self.in_flight_sizes.lock().unwrap();
            for &sz in &sizes {
                *map.entry(sz).or_insert(0) += 1;
            }
        }
        let sizes_guard = InFlightSizesGuard {
            map: Arc::clone(&self.in_flight_sizes),
            sizes,
        };
        let mut pending = self.pending.lock().await;
        pending.retain(|h| !h.is_finished());
        let (delivered, delivery) = oneshot::channel();
        let handle = tokio::spawn(async move {
            let _permit = permit;
            let _sizes_guard = sizes_guard;
            let Completion {
                request,
                nzb_path,
                store,
                job_id,
                heartbeats,
            } = completion;
            // Completion is idempotent on the coordinator: retry on errors.
            for i in 0..5 {
                match client.complete(&request).await {
                    Ok(()) => {
                        drop(heartbeats);
                        // Accepted: the local checkpoint may now be pruned
                        // at the short retention.
                        let now = reborn_core::now_unix();
                        if let Err(e) = store.run(move |s| s.mark_job_delivered(&job_id, now)).await
                        {
                            tracing::debug!(error = %e, "could not mark the job delivered");
                        }
                        let _ = delivered.send(());
                        return;
                    }
                    Err(CoordError::Unauthorized) => break,
                    Err(e) => {
                        tracing::warn!(error = %e, "could not submit result yet");
                        if sleep_or_stop(timing.min_heartbeat * (i + 1), &stop).await {
                            break;
                        }
                    }
                }
            }
            tracing::warn!(nzb = %nzb_path.display(), "result kept locally; coordinator did not accept it");
        });
        pending.push(handle);
        delivery
    }

    /// Awaits every pending submission, up to `limit` overall (shutdown).
    /// Without a limit (before a plain claim or a duplicate check) it waits
    /// for each to finish its retries: a claim must not race a result still
    /// in flight, or the coordinator would see an active assignment.
    async fn wait_idle(&self, limit: Option<Duration>) {
        let mut pending = self.pending.lock().await;
        match limit {
            None => {
                for h in pending.iter_mut() {
                    let _ = h.await;
                }
                pending.clear();
            }
            Some(limit) => {
                let deadline = tokio::time::Instant::now() + limit;
                for h in pending.iter_mut() {
                    let _ = tokio::time::timeout_at(deadline, h).await;
                }
                pending.retain(|h| !h.is_finished());
            }
        }
    }
}

struct CoordinatorDuplicateChecker {
    client: Arc<CoordinatorClient>,
    job_id: String,
    assignment_id: String,
    lease_token: String,
    control: TransferControl,
    stop_reason: Arc<std::sync::Mutex<Option<proto::StopReason>>>,
    /// Results of previous jobs still being submitted: the catalog must
    /// know them before this job asks whether its files are duplicates.
    completions: Arc<Completions>,
    previous_tail: Option<(CancellationToken, Arc<RunObserver>)>,
}

#[async_trait::async_trait]
impl crate::runner::DuplicateChecker for CoordinatorDuplicateChecker {
    async fn is_duplicate(&self, inputs: &[reborn_transfer::engine::FileInput]) -> bool {
        if inputs.is_empty() || self.control.is_cancelled() {
            return false;
        }
        if let Some((finished, observer)) = &self.previous_tail
            && observer
                .files
                .lock()
                .unwrap()
                .iter()
                .any(|(_, size)| inputs.iter().any(|input| Some(input.size) == *size))
        {
            tokio::select! {
                _ = finished.cancelled() => {}
                _ = self.control.token().cancelled() => return false,
            }
        }
        if self.completions.has_size_overlap(inputs) {
            self.completions.wait_idle(None).await;
        }
        // Phase 1: check exact sizes only (0 source bytes downloaded).
        let phase1 = proto::DuplicateCheckRequest {
            assignment_id: self.assignment_id.clone(),
            lease_token: self.lease_token.clone(),
            files: inputs
                .iter()
                .map(|f| proto::DuplicateCheckFile {
                    size: f.size,
                    sample_hash: None,
                })
                .collect(),
        };
        let resp = match self.client.check_duplicate(&phase1).await {
            Ok(Some(r)) => r,
            Ok(None) => return false,
            Err(e) => {
                tracing::debug!(job = %self.job_id, error = %e, "duplicate pre-check skipped");
                return false;
            }
        };
        if resp.status != proto::DuplicateStatus::NeedSamples {
            return false;
        }
        // Phase 2: read 3 x 64 KiB windows per file in parallel across files.
        let sample_futs = inputs.iter().map(|f| {
            crate::runner::compute_source_sample_hash(f.source.as_ref(), f.size, &self.control)
        });
        let samples = futures::future::join_all(sample_futs).await;
        let mut files = Vec::with_capacity(inputs.len());
        for (f, sample_opt) in inputs.iter().zip(samples) {
            let Some(sample_hash) = sample_opt else {
                return false;
            };
            files.push(proto::DuplicateCheckFile {
                size: f.size,
                sample_hash: Some(sample_hash),
            });
        }
        let phase2 = proto::DuplicateCheckRequest {
            assignment_id: self.assignment_id.clone(),
            lease_token: self.lease_token.clone(),
            files,
        };
        match self.client.check_duplicate(&phase2).await {
            Ok(Some(r)) if r.status == proto::DuplicateStatus::Reused => {
                tracing::info!(
                    job = %self.job_id,
                    "exact binary duplicate detected before upload; reusing existing NZB"
                );
                *self.stop_reason.lock().unwrap() = Some(proto::StopReason::AlreadyAvailable);
                self.control.cancel();
                true
            }
            _ => false,
        }
    }
}

struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Refreshes the network figures shown to the user (queue, collaborators,
/// recommended version) and keeps the coordinator's copy of the nick up to
/// date. Failures are ignored: it is informational only.
fn spawn_overview_poller(
    client: Arc<CoordinatorClient>,
    status: Arc<crate::status::RuntimeStatus>,
    worker_id: Option<String>,
    every: Duration,
    wake_updater: Option<Arc<tokio::sync::Notify>>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut last_woken_version: Option<String> = None;
        loop {
            if let Some(id) = &worker_id
                && let Err(e) = sync_nick(&client, &status, id).await
            {
                tracing::debug!(error = %e, "nick not shared yet");
            }
            match client.overview().await {
                Ok(n) => {
                    let newer_min = n
                        .min_worker_version
                        .as_deref()
                        .filter(|v| !proto::version_meets_minimum(crate::status::APP_VERSION, v));
                    let newer_latest = n
                        .latest_worker_version
                        .as_deref()
                        .filter(|v| proto::is_newer_version(v, crate::status::APP_VERSION));
                    let advertised = newer_min.or(newer_latest).map(str::to_string);
                    if let Some(ver) = &advertised
                        && last_woken_version.as_deref() != Some(ver.as_str())
                    {
                        last_woken_version = Some(ver.clone());
                        if let Some(wake) = &wake_updater {
                            wake.notify_one();
                        }
                    } else if advertised.is_none() {
                        last_woken_version = None;
                    }
                    status.set_network(n);
                }
                Err(e) => tracing::debug!(error = %e, "network overview unavailable"),
            }
            tokio::time::sleep(every).await;
        }
    })
}

/// The last confirmed lease deadline on the local monotonic clock.
type LeaseClock = Arc<std::sync::Mutex<std::time::Instant>>;

/// Lease length as granted by the coordinator.
fn lease_len(a: &proto::Assignment) -> Duration {
    Duration::from_secs((a.lease_expires_at - a.assigned_at).max(1) as u64)
}

/// A fresh lease clock for an assignment whose claim request left at
/// `sent` (the coordinator granted the lease after that).
fn lease_clock(a: &proto::Assignment, sent: std::time::Instant) -> LeaseClock {
    Arc::new(std::sync::Mutex::new(sent + lease_len(a)))
}

#[allow(clippy::too_many_arguments)]
fn spawn_heartbeats(
    client: Arc<CoordinatorClient>,
    a: proto::Assignment,
    lease: LeaseClock,
    observer: Arc<RunObserver>,
    control: TransferControl,
    reason: Arc<std::sync::Mutex<Option<proto::StopReason>>>,
    timing: LoopTiming,
    stop: CancellationToken,
    status: Arc<crate::status::RuntimeStatus>,
    lease_visible: Option<Arc<Mutex<bool>>>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let report_lease = |expires| {
            if let Some(visible) = &lease_visible {
                let visible = visible.lock().unwrap();
                if *visible {
                    status.set_lease(Some(expires));
                }
            }
        };
        report_lease(a.lease_expires_at);
        let interval = Duration::from_secs(a.heartbeat_interval_secs).max(timing.min_heartbeat);
        // Lease length as granted by the coordinator; the deadline is tracked
        // on the local monotonic clock (no comparison between machine clocks)
        // and measured from when each successful renewal was *sent*.
        let lease_len = lease_len(&a);
        let margin = (lease_len / 10).max(Duration::from_secs(1));
        // Shared with whoever held this lease before (a prefetch hands its
        // last confirmed deadline over to the run), never restarted.
        let deadline = || *lease.lock().unwrap();
        let lose = |why: &str| {
            tracing::warn!(reason = why, "lease cannot be confirmed; stopping posts");
            *reason.lock().unwrap() = Some(proto::StopReason::LeaseLost);
            control.cancel();
        };
        let mut first_beat = true;
        loop {
            // Wake up for the next heartbeat, or early enough to stop safely.
            // Send the first heartbeat sooner so the coordinator learns the
            // resolved title and upload speed promptly even on small files.
            let wait = if first_beat {
                interval.min(Duration::from_secs(10))
            } else {
                interval
            };
            let until_unsafe = deadline()
                .saturating_duration_since(std::time::Instant::now())
                .saturating_sub(margin);
            // An inherited (prefetch) lease may already be close to its
            // safety margin: renew right away instead of sleeping up to it.
            let nap = if first_beat && until_unsafe < wait {
                Duration::ZERO
            } else {
                wait.min(until_unsafe)
            };
            tokio::select! {
                _ = tokio::time::sleep(nap) => {}
                _ = stop.cancelled() => { control.cancel(); return; }
            }
            first_beat = false;
            let sent = std::time::Instant::now();
            let remaining = deadline()
                .saturating_duration_since(sent)
                .saturating_sub(margin);
            if remaining.is_zero() {
                lose("deadline reached");
                return;
            }
            let t = observer.totals();
            // Once the link is resolved: its provider id (magnets) and file
            // names (any link; the coordinator shows the main one to the
            // other collaborators as the job's title).
            let source_id = observer.source_id.lock().unwrap().clone();
            let files: Vec<proto::ResolvedFile> = observer
                .files
                .lock()
                .unwrap()
                .iter()
                .map(|(n, s)| proto::ResolvedFile {
                    name: n.clone(),
                    size: *s,
                })
                .collect();
            let resolved = (source_id.is_some() || !files.is_empty())
                .then_some(proto::ResolvedInfo { source_id, files });
            let req = proto::HeartbeatRequest {
                assignment_id: a.assignment_id.clone(),
                lease_token: a.lease_token.clone(),
                progress: proto::ProgressReport {
                    bytes_total: t.total_bytes,
                    bytes_confirmed: t.bytes_confirmed,
                    bytes_downloaded: t.bytes_downloaded,
                    bytes_uploaded: t.bytes_uploaded,
                    segments_total: t.total_segments,
                    segments_confirmed: t.segments_confirmed,
                },
                resolved,
            };
            // A renewal must answer before the lease could expire.
            match client
                .heartbeat_within(&req, remaining.min(Duration::from_secs(30)))
                .await
            {
                Ok(r) if r.stop.is_some() => {
                    tracing::info!(reason = ?r.stop, "coordinator asked to stop; no further posts");
                    *reason.lock().unwrap() = r.stop;
                    control.cancel();
                    return;
                }
                // Renewals grant the same lease length from the server's
                // "now", which is after `sent`: a conservative local deadline.
                Ok(r) => {
                    *lease.lock().unwrap() = sent + lease_len;
                    status.coordinator_ok();
                    report_lease(r.lease_expires_at);
                }
                Err(CoordError::Unauthorized) => {
                    // Token revoked: the coordinator already released the job.
                    lose("worker credentials rejected");
                    return;
                }
                Err(e) => {
                    status.coordinator_failed();
                    if std::time::Instant::now() + interval + margin >= deadline() {
                        lose(&e.to_string());
                        return;
                    }
                }
            }
        }
    })
}

/// The protocol form of what the transfer read from a file's headers.
pub(crate) fn proto_media_info(f: &reborn_transfer::FileOutcome) -> Option<proto::FileMediaInfo> {
    let m = f.media_info.as_ref()?;
    Some(proto::FileMediaInfo {
        width: m.width,
        height: m.height,
        video_codec: m.video_codec.clone(),
        hdr_format: m.hdr_format.clone(),
        audio: m
            .audio
            .iter()
            .map(|a| proto::AudioStreamInfo {
                codec: a.codec.clone(),
                channels: a.channels,
                language: a.language.clone(),
            })
            .collect(),
        subtitles: m
            .subtitles
            .iter()
            .map(|s| proto::SubtitleStreamInfo {
                language: s.language.clone(),
                forced: s.forced,
            })
            .collect(),
        duration_secs: m.duration_secs,
        container_title: m.container_title.clone(),
        container_ext: m.container_ext.clone(),
    })
}

/// Two readings of one file combined field by field: `primary` (MediaInfo,
/// made before the upload) wins where it has a value and `secondary` (the
/// transfer's header probe) fills what it lacks. Tracks are matched by
/// position; the longer track list is kept.
pub(crate) fn merge_media_info(
    primary: Option<proto::FileMediaInfo>,
    secondary: Option<proto::FileMediaInfo>,
) -> Option<proto::FileMediaInfo> {
    let (mut a, b) = match (primary, secondary) {
        (Some(a), Some(b)) => (a, b),
        (a, b) => return a.or(b),
    };
    fn text(a: &mut String, b: String) {
        if a.trim().is_empty() {
            *a = b;
        }
    }
    if a.width <= 0 || a.height <= 0 {
        a.width = b.width;
        a.height = b.height;
    }
    text(&mut a.video_codec, b.video_codec);
    let (ha, hb) = (
        a.hdr_format.to_ascii_lowercase(),
        b.hdr_format.to_ascii_lowercase(),
    );
    if ha.trim().is_empty() {
        a.hdr_format = b.hdr_format;
    } else if !hb.trim().is_empty() && !ha.contains(hb.trim()) && !hb.contains(ha.trim()) {
        a.hdr_format = format!("{} / {}", a.hdr_format, b.hdr_format);
    } else if hb.contains(ha.trim()) {
        a.hdr_format = b.hdr_format;
    }
    a.duration_secs = a.duration_secs.or(b.duration_secs);
    text(&mut a.container_title, b.container_title);
    text(&mut a.container_ext, b.container_ext);

    let (mut audio, other) = if b.audio.len() > a.audio.len() {
        (b.audio, std::mem::take(&mut a.audio))
    } else {
        (std::mem::take(&mut a.audio), b.audio)
    };
    let unknown = |l: &str| l.trim().is_empty() || l.eq_ignore_ascii_case("und");
    for (t, o) in audio.iter_mut().zip(other) {
        text(&mut t.codec, o.codec);
        if t.channels <= 0 {
            t.channels = o.channels;
        }
        if unknown(&t.language) && !unknown(&o.language) {
            t.language = o.language;
        }
    }
    a.audio = audio;

    let (mut subs, other) = if b.subtitles.len() > a.subtitles.len() {
        (b.subtitles, std::mem::take(&mut a.subtitles))
    } else {
        (std::mem::take(&mut a.subtitles), b.subtitles)
    };
    for (t, o) in subs.iter_mut().zip(other) {
        if unknown(&t.language) && !unknown(&o.language) {
            t.language = o.language;
        }
        t.forced |= o.forced;
    }
    a.subtitles = subs;
    Some(a)
}

#[cfg(test)]
mod tests {

    #[test]
    fn media_info_readings_complete_each_other() {
        let track = |codec: &str, channels: i64, language: &str| proto::AudioStreamInfo {
            codec: codec.into(),
            channels,
            language: language.into(),
        };
        let mediainfo = proto::FileMediaInfo {
            width: 3840,
            height: 2160,
            video_codec: "h265".into(),
            hdr_format: "HDR10+".into(),
            audio: vec![track("TrueHD", 8, ""), track("AC3", 6, "eng")],
            subtitles: vec![],
            duration_secs: None,
            container_title: String::new(),
            container_ext: String::new(),
        };
        let headers = proto::FileMediaInfo {
            width: 3840,
            height: 2160,
            video_codec: String::new(),
            hdr_format: "Dolby Vision".into(),
            audio: vec![
                track("", 0, "spa"),
                track("AC3", 6, "eng"),
                track("AAC", 2, "spa"),
            ],
            subtitles: vec![proto::SubtitleStreamInfo {
                language: "spa".into(),
                forced: true,
            }],
            duration_secs: Some(6960),
            container_title: "Back to the Future".into(),
            container_ext: "mkv".into(),
        };
        let m = merge_media_info(Some(mediainfo.clone()), Some(headers)).unwrap();
        assert_eq!(m.video_codec, "h265");
        assert_eq!(m.hdr_format, "HDR10+ / Dolby Vision");
        assert_eq!(m.duration_secs, Some(6960));
        assert_eq!(m.container_ext, "mkv");
        assert_eq!(
            m.audio,
            [
                track("TrueHD", 8, "spa"),
                track("AC3", 6, "eng"),
                track("AAC", 2, "spa")
            ]
        );
        assert_eq!(m.subtitles.len(), 1);
        assert_eq!(
            merge_media_info(Some(mediainfo.clone()), None),
            Some(mediainfo.clone())
        );
        assert_eq!(
            merge_media_info(None, Some(mediainfo.clone())),
            Some(mediainfo)
        );
        assert_eq!(merge_media_info(None, None), None);
    }
    use super::*;
    use crate::config::{Paths, UsenetProfile, WorkerConfig};
    use crate::runner::Overrides;
    use crate::secrets::{MemorySecretStore, SecretStore};
    use reborn_core::ByteSize;
    use reborn_providers::net_guard::NetPolicy;
    use reborn_testkit::alldebrid_mock::{AllDebridMock, MOCK_API_KEY, MockLink};
    use reborn_testkit::coordinator_mock::CoordinatorMock;
    use reborn_testkit::http_origin::{FileSpec, HttpOrigin};
    use reborn_testkit::nntp_server::{Fault, MockNntp, MockNntpConfig};

    #[derive(Default)]
    pub(super) struct CompleteGate {
        first: AtomicBool,
        entered: Notify,
        release: Notify,
    }

    impl CompleteGate {
        pub(super) async fn hold_first(&self) {
            if !self.first.swap(true, Ordering::SeqCst) {
                self.entered.notify_one();
                self.release.notified().await;
            }
        }
    }

    async fn until(mut condition: impl AsyncFnMut() -> bool) {
        tokio::time::timeout(Duration::from_secs(10), async {
            while !condition().await {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("worker did not reach expected state");
    }

    #[tokio::test]
    async fn overlapping_job_waits_for_tail_delivery_before_prefetch() {
        check_overlap(OverlapAction::Continue).await;
    }

    #[tokio::test]
    async fn stop_waits_for_overlapping_tail_delivery() {
        check_overlap(OverlapAction::Stop).await;
    }

    #[tokio::test]
    async fn staged_update_waits_for_overlapping_tail_delivery() {
        check_overlap(OverlapAction::StageUpdate).await;
    }

    #[tokio::test]
    async fn account_problem_from_tail_stops_the_foreground() {
        check_overlap(OverlapAction::RejectPost).await;
    }

    #[derive(PartialEq, Eq)]
    enum OverlapAction {
        Continue,
        Stop,
        StageUpdate,
        RejectPost,
    }

    async fn check_overlap(action: OverlapAction) {
        let dir = tempfile::tempdir().unwrap();
        let coordinator = CoordinatorMock::start().await;
        let (_, token) = coordinator.register_worker("overlap-test");
        let ad = AllDebridMock::start().await;
        let origin = HttpOrigin::start().await;
        let nntp = MockNntp::start(MockNntpConfig::default()).await;
        let links = [
            "https://hoster.example/a",
            "https://hoster.example/b",
            "https://hoster.example/c",
        ];
        for (i, (link, size)) in links
            .into_iter()
            .zip([280_000, 900_000, 140_000])
            .enumerate()
        {
            let mut spec = FileSpec::new(size, i as u64);
            if i == 1 {
                spec.throttle_bps = 350_000;
            }
            let name = format!("file-{i}.bin");
            let url = origin.add(&name, spec);
            ad.add_link(
                link,
                MockLink {
                    filename: name,
                    size,
                    download_urls: vec![url],
                    delayed_polls: 0,
                    error: None,
                },
            );
            coordinator.enqueue(link);
        }
        let mut cfg = WorkerConfig::default();
        cfg.par2.redundancy_percent = 50;
        // Keep the first job posting until the next job is the UI foreground.
        cfg.limits.upload = ByteRate(1_000);
        cfg.usenet_profiles.push(UsenetProfile {
            name: "test".into(),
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
        cfg.active_usenet_profile = Some("test".into());
        let secrets = Arc::new(MemorySecretStore::default());
        secrets
            .set(names::ALLDEBRID_API_KEY, &Secret::new(MOCK_API_KEY))
            .unwrap();
        secrets
            .set(&names::usenet_password("test"), &Secret::new("pass"))
            .unwrap();
        let mut ctx = WorkerContext::open(Paths::under(dir.path()), cfg, secrets).unwrap();
        ctx.overrides = Overrides {
            alldebrid_base_url: Some(ad.base_url()),
            policy: NetPolicy::LOCAL_TESTING,
            ..Default::default()
        };
        let ctx = Arc::new(ctx);
        let gate = Arc::new(CompleteGate::default());
        let mut client = CoordinatorClient::new(&coordinator.url, Secret::new(token)).unwrap();
        client.complete_gate = Some(Arc::clone(&gate));
        let client = Arc::new(client);
        let stop = CancellationToken::new();
        let current = Arc::new(tokio::sync::Mutex::new(None::<Arc<RunObserver>>));
        let ready = Arc::new(AtomicBool::new(false));
        let parked = Arc::new(AtomicBool::new(false));
        let task = tokio::spawn(run_loop_with_updates(
            Arc::clone(&ctx),
            Arc::clone(&client),
            stop.clone(),
            LoopTiming::default(),
            Some(Arc::clone(&current)),
            UpdateHooks {
                ready: Some(Arc::clone(&ready)),
                parked: Some(Arc::clone(&parked)),
                wake: None,
            },
        ));
        until(async || {
            current.lock().await.as_ref().is_some_and(|job| {
                job.totals().total_bytes == 900_000 && job.totals().bytes_downloaded > 0
            })
        })
        .await;
        assert_eq!(
            nntp.article_count(),
            0,
            "job 2 read while job 1 still had posts pending"
        );
        if action == OverlapAction::RejectPost {
            nntp.push_faults([Some(Fault::Reject(502, "posting suspended".into()))]);
        }
        ctx.limits.upload.set_rate(ByteRate::UNLIMITED);
        if action == OverlapAction::RejectPost {
            let result = tokio::time::timeout(Duration::from_secs(10), task)
                .await
                .unwrap()
                .unwrap();
            assert!(result.unwrap_err().is_account_problem());
            assert!(current.lock().await.is_none());
            assert_eq!(ad.unlock_count(links[2]), 0);
            assert!(!gate.first.load(Ordering::SeqCst));
            assert!(nntp.state.max_concurrent_connections.load(Ordering::SeqCst) <= 3);
            return;
        }
        tokio::time::timeout(Duration::from_secs(10), gate.entered.notified())
            .await
            .expect("job 1 reached /complete");

        // Job 2's reader has started, including its prefetch signal. The
        // coordinator still holds both assignments until job 1 is delivered.
        assert_eq!(client.overview().await.unwrap().jobs_active, 2);
        assert_eq!(client.overview().await.unwrap().jobs_pending, 1);
        assert_eq!(ad.unlock_count(links[2]), 0);
        if action != OverlapAction::Continue {
            if action == OverlapAction::Stop {
                stop.cancel();
            } else {
                ready.store(true, Ordering::Release);
            }
            until(async || current.lock().await.is_none()).await;
            assert!(!task.is_finished());
            assert!(!parked.load(Ordering::Acquire));
        }
        gate.release.notify_one();

        match action {
            OverlapAction::Continue => {
                until(async || ad.unlock_count(links[2]) > 0).await;
                until(async || coordinator.completed().len() == 3).await;
                stop.cancel();
            }
            OverlapAction::StageUpdate => {
                until(async || parked.load(Ordering::Acquire)).await;
                assert_eq!(coordinator.completed().len(), 2);
                stop.cancel();
            }
            _ => {}
        }
        tokio::time::timeout(Duration::from_secs(10), task)
            .await
            .expect("worker drained")
            .unwrap()
            .unwrap();
        let completed = coordinator.completed();
        assert!(
            completed.iter().any(|r| {
                r.files[0].original_name == "file-0.bin" && r.nzb_xml.contains(".par2")
            })
        );
        if action != OverlapAction::Continue {
            assert_eq!(ad.unlock_count(links[2]), 0);
        }
        assert!(nntp.state.max_concurrent_connections.load(Ordering::SeqCst) <= 3);
    }

    #[test]
    fn coordinator_url_policy() {
        assert!(validate_url("https://coord.example.com").is_ok());
        assert!(validate_url("http://127.0.0.1:8080").is_ok());
        assert!(matches!(
            validate_url("http://coord.example.com"),
            Err(CoordError::Insecure)
        ));
        assert!(matches!(
            validate_url("http://192.168.1.10:8080"),
            Err(CoordError::Insecure)
        ));
        assert!(matches!(
            validate_url("https://u:p@coord.example.com"),
            Err(CoordError::BadUrl)
        ));
        assert!(matches!(validate_url("ftp://x"), Err(CoordError::Insecure)));
    }

    #[test]
    fn credential_persistence_error_redacts_bare_tokens() {
        let token = Secret::new("wkr_mock_sensitive");
        let backend_error = format!("could not save {}", token.expose());
        let error = recovery_error("worker-id", &token, backend_error).to_string();
        assert!(error.contains("worker-id"));
        assert!(error.contains("[REDACTED]"));
        assert!(!error.contains(token.expose()));
    }

    #[test]
    fn account_error_marks_fail_request_retryable() {
        let dir = tempfile::tempdir().unwrap();
        let secrets = Arc::new(crate::secrets::MemorySecretStore::default());
        let ctx = WorkerContext::open(
            crate::config::Paths::under(dir.path()),
            crate::config::WorkerConfig::default(),
            secrets,
        )
        .unwrap();
        let assignment = proto::Assignment {
            assignment_id: "a1".into(),
            job_id: "j1".into(),
            link: "https://hoster.example/file".into(),
            attempt: 1,
            lease_token: "lease-tok".into(),
            assigned_at: 1_700_000_000,
            lease_expires_at: 1_700_000_600,
            heartbeat_interval_secs: 30,
            replica_generation: 0,
        };
        let account_err = WorkerError::AccountProblem("expired api key".into());
        let req = fail_request(&ctx, &assignment, &account_err);
        assert!(
            req.retryable,
            "worker-local account error must requeue job for healthy workers"
        );
        let perm_err = WorkerError::Source(SourceError::Gone("deleted".into()));
        let req_perm = fail_request(&ctx, &assignment, &perm_err);
        assert!(!req_perm.retryable);
    }

    #[test]
    fn completions_size_overlap_only_matches_in_flight_sizes() {
        struct EmptySource;
        #[async_trait::async_trait]
        impl reborn_providers::ByteSource for EmptySource {
            async fn open(
                &self,
                _offset: u64,
            ) -> Result<reborn_providers::OpenedStream, reborn_providers::SourceError> {
                unreachable!()
            }
        }
        let c = Completions::new();
        {
            let mut m = c.in_flight_sizes.lock().unwrap();
            *m.entry(123_456).or_insert(0) += 1;
        }
        let guard = InFlightSizesGuard {
            map: Arc::clone(&c.in_flight_sizes),
            sizes: vec![123_456],
        };
        let mk = |size| reborn_transfer::engine::FileInput {
            file_id: "f".into(),
            job_id: "j".into(),
            file_index: 0,
            file_count: 1,
            original_name: "a.mkv".into(),
            path: vec![],
            size,
            source: Arc::new(EmptySource),
        };
        assert!(c.has_size_overlap(&[mk(123_456)]));
        assert!(!c.has_size_overlap(&[mk(999_999)]));
        drop(guard);
        assert!(!c.has_size_overlap(&[mk(123_456)]));
    }
}
