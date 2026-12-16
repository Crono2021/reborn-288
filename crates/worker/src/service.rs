//! Local worker controls shared by the desktop and browser interfaces.

use crate::config::{Paths, SourceKind, UsenetProfile};
use crate::local_remote::RemoteListing;
use crate::local_upload::{LocalJob, LocalUploadView, LocalUploads};
use crate::requests::{RequestPage, RequestQuery, RequestsClient, RequestsMe};
use crate::runner::{self, RunObserver, WorkerContext};
use crate::secrets::{LayeredStore, SecretStore, names};
use crate::{WorkerConfig, coordinated};
use reborn_core::Secret;
use reborn_transfer::ProgressSnapshot;
use serde::Serialize;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::{Mutex, RwLock};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

pub type Res<T> = Result<T, String>;

const DEFAULT_COORDINATOR: Option<&str> = option_env!("REBORN_DEFAULT_COORDINATOR");

pub struct LocalService {
    paths: Paths,
    secrets: Arc<LayeredStore>,
    web: bool,
    ctx: RwLock<Arc<WorkerContext>>,
    operations: Mutex<Lifecycle>,
    worker_observer: Arc<Mutex<Option<Arc<RunObserver>>>>,
    worker_error: Arc<Mutex<Option<String>>>,
    worker_loop_running: Arc<AtomicBool>,
    worker_parked: Arc<AtomicBool>,
    updater: Arc<reborn_updater::Updater>,
    updater_stop: CancellationToken,
    local_uploads: Arc<LocalUploads>,
}

#[derive(Default)]
struct Lifecycle {
    worker: Option<RunningWorker>,
    updater_started: bool,
    closed: bool,
}

struct RunningWorker {
    stop: CancellationToken,
    task: JoinHandle<()>,
    client: Arc<coordinated::CoordinatorClient>,
}

impl Lifecycle {
    fn running(&self) -> bool {
        self.worker
            .as_ref()
            .is_some_and(|w| !w.task.is_finished() && !w.stop.is_cancelled())
    }

    async fn stop(&mut self) {
        if let Some(worker) = &mut self.worker {
            worker.stop.cancel();
            // Keep the handle in place while awaiting so a cancelled caller
            // cannot leave a previous loop running behind a subsequent start.
            let _ = (&mut worker.task).await;
        }
        self.worker = None;
    }
}

fn err(e: impl std::fmt::Display) -> String {
    reborn_core::redact(&e.to_string())
}

impl LocalService {
    pub fn new() -> Res<Self> {
        Self::open(false)
    }

    pub fn web() -> Res<Self> {
        Self::open(true)
    }

    fn open(web: bool) -> Res<Self> {
        let paths = Paths::resolve().map_err(err)?;
        let config = WorkerConfig::load(&paths.config_file).map_err(err)?;
        let secrets = Arc::new(LayeredStore::system());
        let ctx = WorkerContext::open(paths, config, secrets.clone()).map_err(err)?;
        Self::from_context(ctx, secrets, web)
    }

    /// Constructs the service with an existing context, including its provider overrides.
    pub fn from_context(ctx: WorkerContext, secrets: Arc<LayeredStore>, web: bool) -> Res<Self> {
        if web && let Some(url) = &ctx.config.coordinator.url {
            coordinator_url(url)?;
        }
        ctx.status.want_nick(ctx.config.nick.clone());
        let component = if web {
            reborn_updater::Component::Cli
        } else {
            reborn_updater::Component::Desktop
        };
        let updater = Arc::new(
            reborn_updater::Updater::new(reborn_updater::UpdaterConfig::for_component(
                component,
                crate::status::APP_VERSION,
                ctx.config.auto_update,
            ))
            .map_err(err)?,
        );
        let local_uploads = if web {
            LocalUploads::default()
        } else {
            LocalUploads::open(ctx.paths.data_dir.join("local_uploads.json")).map_err(err)?
        };
        Ok(Self {
            paths: ctx.paths.clone(),
            secrets,
            web,
            ctx: RwLock::new(Arc::new(ctx)),
            operations: Mutex::default(),
            worker_observer: Arc::default(),
            worker_error: Arc::default(),
            worker_loop_running: Arc::new(AtomicBool::new(false)),
            worker_parked: Arc::new(AtomicBool::new(false)),
            updater,
            updater_stop: CancellationToken::new(),
            local_uploads: Arc::new(local_uploads),
        })
    }

    pub fn secrets(&self) -> Arc<LayeredStore> {
        Arc::clone(&self.secrets)
    }

    pub fn data_dir(&self) -> &std::path::Path {
        &self.paths.data_dir
    }

    pub async fn auto_start(&self) -> Res<()> {
        let mut lifecycle = self.operations.lock().await;
        if lifecycle.closed {
            return Err("worker service is shutting down".into());
        }
        if !lifecycle.updater_started && !lifecycle.closed {
            lifecycle.updater_started = true;
            let loop_running = Arc::clone(&self.worker_loop_running);
            let parked = Arc::clone(&self.worker_parked);
            self.updater.spawn_auto_loop(
                move || !loop_running.load(Ordering::Acquire) || parked.load(Ordering::Acquire),
                self.updater_stop.clone(),
            );
        }
        let ctx = self.ctx.read().await.clone();
        // Local uploads do not depend on coordinator readiness or its pull loop.
        self.local_uploads.resume_pending(ctx.clone());
        if self.readiness(&ctx)?.complete() {
            self.start_worker(&mut lifecycle, ctx).await?;
        }
        Ok(())
    }

    pub async fn shutdown(&self) {
        let mut lifecycle = self.operations.lock().await;
        lifecycle.closed = true;
        self.local_uploads.preserve_for_restart();
        let _ = self
            .local_uploads
            .wait_stopped(std::time::Duration::from_secs(2))
            .await;
        self.updater_stop.cancel();
        lifecycle.stop().await;
    }

    /// Queues an upload of local files («Subir» tab). Needs only a Usenet
    /// upload account: no origin, and the worker loop need not be running.
    pub async fn upload_local(&self, job: LocalJob) -> Res<String> {
        let lifecycle = self.operations.lock().await;
        if lifecycle.closed {
            return Err("worker service is shutting down".into());
        }
        let ctx = self.ctx.read().await.clone();
        // Joined uploads are shared with the coordinator: never anonymously.
        let settings = &ctx.config.coordinator;
        if settings.enabled && settings.url.is_some() && ctx.config.nick.is_none() {
            return Err("nick_required".into());
        }
        self.local_uploads.start(ctx, job).map_err(err)
    }

    /// Queues the finished upload `id` again from scratch («Subir de nuevo
    /// desde cero»): new articles, without reusing its checkpoints.
    pub async fn upload_local_fresh(&self, id: &str) -> Res<String> {
        let job = self.local_uploads.fresh_job(id).map_err(err)?;
        self.upload_local(job).await
    }

    async fn requests_client(&self) -> Res<RequestsClient> {
        let ctx = self.ctx.read().await.clone();
        RequestsClient::for_context(&ctx).map_err(err)
    }

    /// Who the request site says this worker is (its nick).
    pub async fn requests_me(&self) -> Res<RequestsMe> {
        self.requests_client().await?.me().await.map_err(err)
    }

    /// Requests on the request site.
    pub async fn requests_list(&self, query: RequestQuery) -> Res<RequestPage> {
        self.requests_client()
            .await?
            .list(&query)
            .await
            .map_err(err)
    }

    /// Takes a request («En curso»), lets it go (`approved`) or marks it done.
    pub async fn requests_set_status(&self, id: u64, status: &str) -> Res<()> {
        if !matches!(status, "in_progress" | "approved" | "done") {
            return Err("requests_forbidden".into());
        }
        self.requests_client()
            .await?
            .set_status(id, status)
            .await
            .map_err(err)
    }

    pub fn local_uploads(&self) -> Vec<LocalUploadView> {
        self.local_uploads.list()
    }

    /// Videos and subtitles of an AllDebrid link for «Subir» (headers read
    /// in streaming; nothing is downloaded to disk). `password` opens its
    /// encrypted archives.
    pub async fn list_remote_link(&self, link: &str, password: Option<&str>) -> Res<RemoteListing> {
        let ctx = self.ctx.read().await.clone();
        ctx.list_remote_link(link, password).await.map_err(err)
    }

    /// Videos and subtitles streamed directly from a download URL.
    pub async fn list_remote_direct(
        &self,
        links: &str,
        password: Option<&str>,
    ) -> Res<RemoteListing> {
        let ctx = self.ctx.read().await.clone();
        ctx.list_remote_direct(links, password).await.map_err(err)
    }

    /// Direct links with optional full downloads of archive volumes approved
    /// by the user. The returned folder contains the completed volumes.
    pub async fn list_remote_direct_with_fallback(
        &self,
        links: &str,
        password: Option<&str>,
        allow_download: bool,
    ) -> Res<(Vec<RemoteListing>, Option<std::path::PathBuf>)> {
        let ctx = self.ctx.read().await.clone();
        ctx.list_remote_direct_with_fallback(links, password, allow_download)
            .await
            .map_err(err)
    }

    pub async fn list_remote_direct_controlled(
        &self,
        links: &str,
        password: Option<&str>,
        allow_download: bool,
        control: &crate::local_remote::DirectDownloadControl,
    ) -> Res<(Vec<RemoteListing>, Option<std::path::PathBuf>)> {
        let ctx = self.ctx.read().await.clone();
        ctx.list_remote_direct_controlled(links, password, allow_download, control)
            .await
            .map_err(err)
    }

    /// Videos and subtitles inside the archives (`.rar` sets, `.001`
    /// splits) under files or folders of this computer, for «Subir».
    pub async fn list_disk_archives(
        &self,
        paths: &[std::path::PathBuf],
        password: Option<&str>,
    ) -> Res<Vec<RemoteListing>> {
        let ctx = self.ctx.read().await.clone();
        ctx.list_disk_archives(paths, password).await.map_err(err)
    }

    /// Videos and subtitles of an NZB file on this computer for «Subir».
    pub async fn list_remote_nzb(&self, path: &std::path::Path) -> Res<RemoteListing> {
        let ctx = self.ctx.read().await.clone();
        ctx.list_remote_nzb(path).await.map_err(err)
    }

    pub fn local_upload_nzb(&self, id: &str) -> Option<String> {
        self.local_uploads.nzb(id)
    }

    pub fn local_upload_pause(&self, id: &str, paused: bool) -> bool {
        self.local_uploads.set_paused(id, paused)
    }

    pub fn local_upload_cancel(&self, id: &str) -> bool {
        self.local_uploads.cancel(id)
    }

    pub fn local_upload_dismiss(&self, id: &str) -> bool {
        self.local_uploads.dismiss(id)
    }

    pub async fn update_status(&self) -> Res<reborn_updater::UpdateStatus> {
        Ok(self.updater.status())
    }

    pub async fn update_check(&self) -> Res<reborn_updater::UpdateStatus> {
        self.updater.check_now().await.map_err(err)
    }

    pub async fn update_apply(&self) -> Res<reborn_updater::UpdateStatus> {
        self.updater
            .prepare_and_schedule_restart(std::time::Duration::from_millis(350))
            .await
            .map_err(err)
    }

    /// Starts the coordinator pull loop if it is not running.
    async fn start_worker(&self, lifecycle: &mut Lifecycle, ctx: Arc<WorkerContext>) -> Res<()> {
        if lifecycle.closed {
            return Err("worker service is shutting down".into());
        }
        if lifecycle.running() {
            return Ok(());
        }
        // No anonymous collaborators: the coordinator must know who uploads.
        // Not an error for the caller (start-up, saving settings): the loop
        // just stays stopped and «Colaborar» shows why, with a way to fix it.
        if ctx.config.nick.is_none() {
            lifecycle.stop().await;
            *self.worker_error.lock().await = Some(NICK_REQUIRED.to_string());
            return Ok(());
        }
        lifecycle.stop().await;
        let client = Arc::new(coordinated::client_for(&ctx).map_err(err)?);
        let stop = CancellationToken::new();
        *self.worker_error.lock().await = None;
        let obs = Arc::clone(&self.worker_observer);
        let werr = Arc::clone(&self.worker_error);
        let loop_running = Arc::clone(&self.worker_loop_running);
        let parked = Arc::clone(&self.worker_parked);
        let task_stop = stop.clone();
        let updates = coordinated::UpdateHooks {
            ready: Some(self.updater.update_ready_flag()),
            parked: Some(Arc::clone(&parked)),
            wake: Some(self.updater.wake_handle()),
        };
        loop_running.store(true, Ordering::Release);
        let loop_client = Arc::clone(&client);
        let task = tokio::spawn(async move {
            struct RunningGuard(Arc<AtomicBool>, Arc<AtomicBool>);
            impl Drop for RunningGuard {
                fn drop(&mut self) {
                    self.1.store(false, Ordering::Release);
                    self.0.store(false, Ordering::Release);
                }
            }
            let _guard = RunningGuard(loop_running, parked);
            let result = coordinated::run_loop_with_updates(
                ctx,
                loop_client,
                task_stop,
                Default::default(),
                Some(Arc::clone(&obs)),
                updates,
            )
            .await;
            *obs.lock().await = None;
            if let Err(e) = result {
                *werr.lock().await = Some(err(e));
            }
        });
        lifecycle.worker = Some(RunningWorker { stop, task, client });
        Ok(())
    }

    /// Restarts the loop after an account or coordinator change.
    async fn restart_worker(&self, lifecycle: &mut Lifecycle) -> Res<()> {
        let was_running = lifecycle.running();
        lifecycle.stop().await;
        let ctx = self.ctx.read().await.clone();
        if was_running || self.readiness(&ctx)?.complete() {
            self.start_worker(lifecycle, ctx).await?;
        }
        Ok(())
    }

    /// Rebuilds the context after a configuration change; live limits are
    /// applied to the shared limiters so running transfers pick them up.
    async fn reload(&self, config: WorkerConfig) -> Res<()> {
        let old = self.ctx.read().await.clone();
        let mut ctx =
            WorkerContext::open(self.paths.clone(), config, self.secrets.clone()).map_err(err)?;
        ctx.config.save(&self.paths.config_file).map_err(err)?;
        old.limits.download.set_rate(ctx.config.limits.download);
        old.limits.upload.set_rate(ctx.config.limits.upload);
        *old.network.write().unwrap() = ctx.config.network.clone();
        ctx.overrides = old.overrides.clone();
        // keep the same limiter / network objects so running transfers and loops
        // follow changes without restarting the worker or the app
        ctx.limits = Arc::clone(&old.limits);
        ctx.network = Arc::clone(&old.network);
        ctx.scheduler = Arc::clone(&old.scheduler);
        ctx.job_slots = Arc::clone(&old.job_slots); // takes effect on restart
        ctx.replica = Arc::clone(&old.replica);
        ctx.status = Arc::clone(&old.status);
        ctx.scheduler.lock().await.policy = ctx.config.schedule.clone();
        // a new nick is shared with the coordinator on the next contact
        ctx.status.want_nick(ctx.config.nick.clone());
        *self.ctx.write().await = Arc::new(ctx);
        Ok(())
    }

    /// What is configured, from the config and the secret store.
    fn readiness(&self, ctx: &WorkerContext) -> Res<Readiness> {
        let has = |name: &str| -> Res<bool> {
            match ctx.secrets.get(name) {
                Ok(secret) => Ok(secret.is_some()),
                // Allow the web UI to open while a mounted secret is missing
                // or unreadable. The account check reports its specific error.
                Err(_) if self.web => Ok(false),
                Err(e) => Err(err(e)),
            }
        };
        let profile_ready = |p: Option<&UsenetProfile>| -> Res<bool> {
            Ok(match p {
                Some(p) => p.username.is_none() || has(&names::usenet_password(&p.name))?,
                None => false,
            })
        };
        let alldebrid = has(names::ALLDEBRID_API_KEY)?;
        let destination = profile_ready(ctx.config.active_profile())?;
        let source_usenet = profile_ready(ctx.config.source_profile())?;
        let source = match ctx.config.source {
            Some(SourceKind::Alldebrid) => alldebrid,
            Some(SourceKind::Usenet) => source_usenet,
            None => alldebrid || source_usenet,
        };
        let joined = ctx.config.coordinator.enabled
            && ctx.config.coordinator.url.is_some()
            && (ctx.config.coordinator.worker_id.is_some()
                || ctx.config.coordinator.consent_at.is_some())
            && has(names::COORDINATOR_TOKEN)?;
        Ok(Readiness {
            alldebrid,
            source,
            source_usenet,
            destination,
            joined,
        })
    }

    pub async fn overview(&self) -> Res<Overview> {
        let ctx = self.ctx.read().await.clone();
        let ready = self.readiness(&ctx)?;
        let avail = ctx.availability().await;
        let usage = serde_json::to_value(&ctx.scheduler.lock().await.counters).map_err(err)?;
        let running = self.operations.lock().await.running();
        let observer = self.worker_observer.lock().await.clone();
        let job = observer.as_ref().map(|o| o.totals());
        let current_file = observer
            .as_ref()
            .and_then(|o| o.files.lock().unwrap().first().map(|(n, _)| n.clone()));
        let status = ctx.status.snapshot();
        // Refresh the premium expiry in the background, at most every 6 h.
        let stale = status
            .premium_checked_at
            .is_none_or(|t| reborn_core::now_unix() - t > PREMIUM_REFRESH_SECS);
        if ready.alldebrid && ctx.config.accepts_hoster_links() && stale {
            // mark as checked now so concurrent polls do not start more checks
            ctx.status
                .set_premium(status.premium.unwrap_or(false), status.premium_until);
            let c = Arc::clone(&ctx);
            tokio::spawn(async move {
                if let Ok(a) = runner::check_alldebrid(&c).await {
                    c.status.set_premium(a.is_premium, a.premium_until);
                }
            });
        }
        Ok(Overview {
            alldebrid_configured: ready.alldebrid,
            proxy_passwords_configured: ProxyPasswordsView {
                alldebrid: matches!(
                    ctx.secrets.get(&names::proxy_password("alldebrid")),
                    Ok(Some(_))
                ),
                direct: matches!(
                    ctx.secrets.get(&names::proxy_password("direct")),
                    Ok(Some(_))
                ),
            },
            upload_from_link: ready.alldebrid,
            upload_from_nzb: ready.source_usenet,
            source: ctx.config.source,
            checker_profile: ctx
                .config
                .selected_checker_profile()
                .map(|p| p.name.clone()),
            source_configured: ready.source,
            destination_configured: ready.destination,
            coordinator_joined: ready.joined,
            keyring_available: self.secrets.keyring_available(),
            coordinator_url: ctx.config.coordinator.url.clone(),
            default_coordinator_url: DEFAULT_COORDINATOR,
            worker_running: running,
            worker_error: self.worker_error.lock().await.clone(),
            connections_open: job.map_or(0, |j| j.connections_open),
            worker_job: job,
            current_file,
            availability: serde_json::to_value(&avail).map_err(err)?,
            usage,
            language: ctx.config.language.clone(),
            setup_complete: ready.complete(),
            bytes_down_total: ctx.limits.download.total(),
            bytes_up_total: ctx.limits.upload.total(),
            connections_max: ctx
                .config
                .upload_profiles()
                .iter()
                .map(|p| p.connections())
                .sum(),
            usenet_accounts: ctx
                .config
                .usenet_profiles
                .iter()
                .map(|p| AccountView {
                    name: p.name.clone(),
                    host: p.host.clone(),
                    role: ctx.config.role_of(p),
                    enabled: p.enabled,
                    connections: p.connections(),
                    bytes_up_total: ctx.limits.uploaded_by(&reborn_transfer::account_key(
                        &p.host,
                        p.username.as_deref(),
                    )),
                    ready: p.username.is_none()
                        || matches!(
                            ctx.secrets.get(&names::usenet_password(&p.name)),
                            Ok(Some(_))
                        ),
                })
                .collect(),
            update_available: if self.web {
                None
            } else {
                crate::status::update_available(status.network.as_ref())
            },
            update_required_version: crate::status::update_required(
                status.update_required_version.as_deref(),
                status.network.as_ref(),
            ),
            update_status: self.updater.status(),
            status,
            app_version: crate::status::APP_VERSION,
        })
    }

    /// Collaborators, ranking and catalog progress. `None` when not joined to a
    /// coordinator or when the coordinator is older. The nick is shared first
    /// if the coordinator does not have it yet.
    pub async fn network_community(&self) -> Res<Option<reborn_protocol::CommunityOverview>> {
        let ctx = self.ctx.read().await.clone();
        if !ctx.config.coordinator.enabled {
            return Ok(None);
        }
        let client = coordinated::client_for(&ctx).map_err(err)?;
        if let Some(id) = coordinated::nick_identity(&ctx.config.coordinator)
            && let Err(e) = coordinated::sync_nick(&client, &ctx.status, id).await
        {
            tracing::debug!(error = %e, "nick not shared yet");
        }
        client.community().await.map_err(err)
    }

    pub async fn get_config(&self) -> Res<WorkerConfig> {
        Ok(self.ctx.read().await.config.clone())
    }

    /// Saves the configuration. With `restart`, the worker is restarted so it
    /// uses new accounts right away (it only reads them when it starts).
    pub async fn save_config(&self, config: WorkerConfig, restart: Option<bool>) -> Res<()> {
        let mut lifecycle = self.operations.lock().await;
        config.validate().map_err(err)?;
        if self.web
            && let Some(url) = &config.coordinator.url
        {
            coordinator_url(url)?;
        }
        let auto_update = config.auto_update;
        self.reload(config).await?;
        self.updater.set_auto_update(auto_update);
        if restart.unwrap_or(false) {
            self.restart_worker(&mut lifecycle).await?;
        }
        // New or edited accounts get their spool fingerprint in the background.
        let ctx = self.ctx.read().await.clone();
        tokio::spawn(async move {
            ctx.refresh_missing_usenet_fingerprints().await;
        });
        Ok(())
    }

    /// Stores a secret typed by the user. `kind`: "alldebrid" | "usenet" | "proxy".
    pub async fn set_secret(
        &self,
        kind: String,
        profile: Option<String>,
        value: String,
    ) -> Res<()> {
        let name = match kind.as_str() {
            "alldebrid" => names::ALLDEBRID_API_KEY.to_string(),
            "usenet" => names::usenet_password(profile.as_deref().ok_or("profile required")?),
            "proxy" => {
                let provider = profile
                    .as_deref()
                    .and_then(crate::config::ProxyProvider::parse)
                    .ok_or("proxy provider required (alldebrid | direct)")?;
                names::proxy_password(provider.as_str())
            }
            _ => return Err("unknown secret kind".into()),
        };
        let v = Secret::new(value.trim());
        if v.is_empty() {
            if kind == "proxy" {
                let _ = self.secrets.session.delete(&name);
                if self.secrets.keyring_available() {
                    let _ = self.secrets.delete(&name);
                }
                return Ok(());
            }
            return Err("empty value".into());
        }
        let result = match self.secrets.set(&name, &v) {
            Ok(()) => Ok(()),
            Err(_) => {
                // No keyring: keep it for this session only, never on disk.
                if !self.web {
                    self.secrets.session.set(&name, &v).map_err(err)?;
                }
                Err("no_keyring".into())
            }
        };
        // A new password may mean another account: measure it again.
        if kind == "usenet"
            && let Some(profile) = profile
        {
            self.ctx
                .read()
                .await
                .invalidate_usenet_fingerprint(&profile);
        }
        result
    }

    pub async fn check_network_proxy(&self, provider: String) -> Res<runner::ProxyCheck> {
        let provider = crate::config::ProxyProvider::parse(&provider)
            .ok_or_else(|| format!("unknown proxy provider '{provider}'"))?;
        let ctx = self.ctx.read().await.clone();
        runner::check_network_proxy(&ctx, provider)
            .await
            .map_err(err)
    }

    pub async fn check_alldebrid(&self) -> Res<serde_json::Value> {
        let ctx = self.ctx.read().await.clone();
        let a = runner::check_alldebrid(&ctx).await.map_err(err)?;
        Ok(
            serde_json::json!({ "username": a.username, "premium": a.is_premium, "premium_until": a.premium_until }),
        )
    }

    /// Checks a Usenet account: the one named `profile`, or the main one of
    /// `role`: "destination" (default) or "source".
    pub async fn check_usenet(
        &self,
        role: Option<String>,
        profile: Option<String>,
    ) -> Res<reborn_nntp::ConnectionCheck> {
        let ctx = self.ctx.read().await.clone();
        let profile = match (profile.as_deref(), role.as_deref()) {
            (Some(name), _) => ctx
                .config
                .usenet_profiles
                .iter()
                .find(|p| p.name == name)
                .ok_or_else(|| format!("unknown Usenet profile '{name}'"))?,
            (None, Some("source")) => ctx.source_profile().map_err(err)?,
            (None, _) => ctx.profile().map_err(err)?,
        };
        runner::check_usenet_profile(&ctx, profile)
            .await
            .map_err(err)
    }

    pub async fn set_manual_pause(&self, paused: bool) -> Res<()> {
        let ctx = self.ctx.read().await.clone();
        let mut s = ctx.scheduler.lock().await;
        s.set_manual_pause(paused);
        if !paused {
            s.skip_break();
        }
        s.save(&ctx.paths.counters_file()).map_err(err)
    }

    /// Restarts the total upload cap (`stop_after_upload`) from zero.
    pub async fn reset_upload_cap(&self) -> Res<()> {
        let ctx = self.ctx.read().await.clone();
        let mut s = ctx.scheduler.lock().await;
        s.reset_upload_cap();
        s.save(&ctx.paths.counters_file()).map_err(err)
    }

    /// Joins the coordinator and starts working when the accounts are ready.
    pub async fn coordinator_join(
        &self,
        url: String,
        token: String,
        name: String,
        consent: bool,
    ) -> Res<String> {
        let mut lifecycle = self.operations.lock().await;
        if !consent {
            return Err(err(coordinated::CoordError::NoConsent));
        }
        if self.web {
            coordinator_url(&url)?;
        }
        let mut ctx = WorkerContext::open(
            self.paths.clone(),
            self.ctx.read().await.config.clone(),
            self.secrets.clone(),
        )
        .map_err(err)?;
        let id = if self.web && token.is_empty() {
            let token = self
                .secrets
                .get(names::COORDINATOR_TOKEN)
                .map_err(err)?
                .ok_or(
                    "set REBORN_COORDINATOR_TOKEN_FILE to a file containing your worker token",
                )?;
            coordinated::join_with_worker_token(&mut ctx, &url, token, consent)
                .await
                .map_err(err)?;
            String::new()
        } else {
            if !self.secrets.keyring_available() {
                return Err(
                    "no system keyring; enroll with `reborn coordinator join` and set \
                    REBORN_COORDINATOR_TOKEN_FILE to the generated worker token file"
                        .into(),
                );
            }
            coordinated::join(&mut ctx, &url, &Secret::new(token), &name, consent)
                .await
                .map_err(err)?
        };
        self.reload(ctx.config.clone()).await?;
        self.restart_worker(&mut lifecycle).await?;
        Ok(id)
    }

    /// Changes the coordinator address without leaving: the worker keeps its
    /// token and identity. A running loop switches to the new address in
    /// place, so a transfer in progress is not interrupted.
    pub async fn coordinator_set_url(&self, url: String) -> Res<()> {
        let lifecycle = self.operations.lock().await;
        coordinator_url(&url)?;
        let mut ctx = WorkerContext::open(
            self.paths.clone(),
            self.ctx.read().await.config.clone(),
            self.secrets.clone(),
        )
        .map_err(err)?;
        coordinated::change_url(&mut ctx, &url).await.map_err(err)?;
        self.reload(ctx.config.clone()).await?;
        if let Some(worker) = lifecycle.worker.as_ref() {
            worker.client.set_base(&url).map_err(err)?;
        }
        Ok(())
    }

    pub async fn coordinator_leave(&self) -> Res<()> {
        let mut lifecycle = self.operations.lock().await;
        lifecycle.stop().await;
        let mut ctx = WorkerContext::open(
            self.paths.clone(),
            self.ctx.read().await.config.clone(),
            self.secrets.clone(),
        )
        .map_err(err)?;
        coordinated::leave(&mut ctx).map_err(err)?;
        self.reload(ctx.config.clone()).await
    }

    pub async fn worker_start(&self) -> Res<()> {
        let mut lifecycle = self.operations.lock().await;
        let ctx = self.ctx.read().await.clone();
        self.start_worker(&mut lifecycle, ctx).await
    }

    pub async fn worker_stop(&self) -> Res<()> {
        self.operations.lock().await.stop().await;
        Ok(())
    }
}

/// Error text when collaborating without a nick (the app maps it to Settings).
pub const NICK_REQUIRED: &str = "nick required: set a nickname to collaborate";

fn coordinator_url(raw: &str) -> Res<()> {
    let url = url::Url::parse(raw.trim()).map_err(|_| "invalid coordinator URL")?;
    if !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err("coordinator URL must not contain credentials, a query or a fragment".into());
    }
    Ok(())
}

struct Readiness {
    alldebrid: bool,
    source: bool,
    /// A Usenet account to download NZB articles from is ready.
    source_usenet: bool,
    destination: bool,
    joined: bool,
}

impl Readiness {
    fn complete(&self) -> bool {
        self.source && self.destination && self.joined
    }
}

#[derive(Serialize)]
pub struct Overview {
    alldebrid_configured: bool,
    proxy_passwords_configured: ProxyPasswordsView,
    /// «Subir» can take an AllDebrid link (the account is configured).
    upload_from_link: bool,
    /// «Subir» can take an NZB (a Usenet account to download from is ready).
    upload_from_nzb: bool,
    source: Option<SourceKind>,
    checker_profile: Option<String>,
    source_configured: bool,
    destination_configured: bool,
    coordinator_joined: bool,
    keyring_available: bool,
    coordinator_url: Option<String>,
    default_coordinator_url: Option<&'static str>,
    worker_running: bool,
    worker_error: Option<String>,
    worker_job: Option<ProgressSnapshot>,
    /// Name of the file being transferred (local only, never sent).
    current_file: Option<String>,
    availability: serde_json::Value,
    usage: serde_json::Value,
    language: String,
    setup_complete: bool,
    /// Bytes ever moved by this process (the UI derives speeds from deltas).
    bytes_down_total: u64,
    bytes_up_total: u64,
    connections_open: u64,
    connections_max: usize,
    status: crate::status::StatusSnapshot,
    app_version: &'static str,
    update_available: Option<String>,
    update_required_version: Option<String>,
    update_status: reborn_updater::UpdateStatus,
    /// Usenet accounts with what each is used for.
    usenet_accounts: Vec<AccountView>,
}

#[derive(Serialize)]
struct ProxyPasswordsView {
    alldebrid: bool,
    direct: bool,
}

#[derive(Serialize)]
struct AccountView {
    name: String,
    host: String,
    role: Option<crate::config::UsenetRole>,
    enabled: bool,
    /// Connections the app opens on it.
    connections: usize,
    /// Bytes posted through it since the worker started (per-account speed).
    bytes_up_total: u64,
    /// Password stored (or not needed).
    ready: bool,
}

/// How often the AllDebrid premium expiry is re-checked.
const PREMIUM_REFRESH_SECS: i64 = 6 * 3600;
