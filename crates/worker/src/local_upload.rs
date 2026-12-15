//! Local uploads («Subir» tab): publish files to Usenet, keep their manifest
//! on disk and send the generated NZB to the joined coordinator from memory.

use crate::config::write_private;
use crate::coordinated::{CoordinatorClient, client_for};
use crate::local_remote::{RemoteFileRef, RemoteOrigin, downloads_from_usenet, nzb_unchanged};
use crate::nzb_source::NzbFetch;
use crate::runner::{
    RunObserver, WorkerContext, WorkerError, compute_source_sample_hash, stable_id,
};
use reborn_protocol as proto;
pub use reborn_protocol::{LocalMediaKind, LocalMediaMetadata};
use reborn_providers::{ByteSource, LocalFileSource, local_file_validators};
use reborn_transfer::engine::FileInput;
use reborn_transfer::job::JobOutcome;
use reborn_transfer::naming::{Manifest, sanitize_file_name};
use reborn_transfer::{Progress, ProgressSnapshot, TransferControl, TransferError};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Automatic resumptions after retryable errors (network, server busy).
const MAX_ATTEMPTS: u32 = 5;
/// Finished uploads kept in the list (the oldest go first).
const MAX_FINISHED: usize = 200;
/// Bound the transient NZB fallback cache to avoid retaining unbounded XML.
const MAX_NZB_CACHE_BYTES: usize = 32 * 1024 * 1024;

/// One file of a local upload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalFile {
    /// Absolute path on this computer. Never sent anywhere.
    pub path: PathBuf,
    /// Name recorded in the manifest (already normalized by the caller).
    pub name: String,
    /// Logical folders, e.g. `["Dark (2017)", "Temporada 2"]`.
    #[serde(default)]
    pub folder: Vec<String>,
    /// For a job with a [`LocalJob::remote`] origin: which of its files this
    /// is (`path` is then empty and unused).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote: Option<RemoteFileRef>,
    /// MediaInfo analysis made before the upload («Subir»). Sent completed
    /// with what the transfer reads from the container headers: each has
    /// details the other misses (HDR10+ lives in the video stream).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media_info: Option<proto::FileMediaInfo>,
}

/// What to upload: the files of one movie or episode.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalJob {
    /// Normalized title, used for the NZB and manifest file names.
    pub title: String,
    pub files: Vec<LocalFile>,
    /// Upload account to post with (a profile name); `None` = every upload
    /// account, like coordinator jobs.
    #[serde(default)]
    pub account: Option<String>,
    #[serde(default)]
    pub metadata: Option<LocalMediaMetadata>,
    /// Set by «Subir de nuevo desde cero»: a nonce that gives the job a new
    /// id, so nothing is taken from the previous upload's checkpoints and
    /// every article is posted again with new Message-IDs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fresh: Option<String>,
    /// Streamed from an AllDebrid link or an NZB instead of local files
    /// (never written to disk).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote: Option<RemoteOrigin>,
}

#[derive(Debug)]
pub struct LocalJobResult {
    pub job_id: String,
    pub manifest_path: PathBuf,
    pub nzb_xml: String,
    pub outcome: JobOutcome,
}

/// A local file checked before the upload: its size and modification time.
struct Checked {
    size: u64,
    mtime: Option<u64>,
}

fn invalid(msg: impl Into<String>) -> WorkerError {
    WorkerError::Other(msg.into())
}

/// A name the manifest can hold: one plain path component.
fn valid_component(name: &str) -> bool {
    !name.trim().is_empty()
        && name.len() <= 255
        && !name.contains(['/', '\\'])
        && name != "."
        && name != ".."
        && !name.chars().any(char::is_control)
}

impl LocalJob {
    fn check(&self) -> Result<Vec<Checked>, WorkerError> {
        if self.files.is_empty() {
            return Err(invalid("local upload without files"));
        }
        if self.files.len() > 1000 {
            return Err(invalid("local upload with too many files"));
        }
        if let Some(origin) = &self.remote {
            nzb_unchanged(origin)?;
        }
        let mut names = std::collections::HashSet::new();
        self.files
            .iter()
            .map(|f| {
                if !valid_component(&f.name) || !f.folder.iter().all(|c| valid_component(c)) {
                    return Err(invalid("invalid name in local upload"));
                }
                if !names.insert((f.folder.clone(), f.name.clone())) {
                    return Err(invalid("duplicate name in local upload"));
                }
                match (&self.remote, &f.remote) {
                    (Some(_), Some(r)) if r.size == 0 => {
                        return Err(invalid("empty file in local upload"));
                    }
                    (Some(_), Some(r)) => {
                        return Ok(Checked {
                            size: r.size,
                            mtime: None,
                        });
                    }
                    (None, None) => {}
                    _ => return Err(invalid("invalid remote file in local upload")),
                }
                if !f.path.is_absolute() {
                    return Err(invalid("local upload path is not absolute"));
                }
                let (size, mtime) = local_file_validators(&f.path)?;
                if size == 0 {
                    return Err(invalid("empty file in local upload"));
                }
                Ok(Checked { size, mtime })
            })
            .collect()
    }

    /// Stable id: the same files (path, size, modification time) get the
    /// same id, so an interrupted upload resumes from its checkpoints.
    fn id_of(&self, checked: &[Checked]) -> String {
        let mut parts: Vec<String> = vec!["local".into()];
        // checkpoints are per server: another account is another job
        if let Some(a) = &self.account {
            parts.push(format!("account:{a}"));
        }
        if let Some(nonce) = &self.fresh {
            parts.push(format!("fresh:{nonce}"));
        }
        if let Some(origin) = &self.remote {
            parts.push(format!("remote:{}", origin.key()));
        }
        for (f, c) in self.files.iter().zip(checked) {
            if let Some(r) = &f.remote {
                parts.push(format!("remote-file:{}", r.index));
                parts.push(r.name.clone());
                parts.push(r.source_file_id.clone().unwrap_or_default());
                parts.push(c.size.to_string());
                if let Some(archive) = &r.archive {
                    parts.push(format!("archive:{}", archive.member));
                    for v in &archive.volumes {
                        parts.push(format!("volume:{}:{}:{}", v.index, v.name, v.size));
                    }
                }
                continue;
            }
            parts.push(f.path.to_string_lossy().into_owned());
            parts.push(c.size.to_string());
            parts.push(c.mtime.map(|m| m.to_string()).unwrap_or_default());
        }
        let refs: Vec<&str> = parts.iter().map(String::as_str).collect();
        stable_id(&refs)
    }

    /// Checks the files and returns the job's stable id.
    pub fn job_id(&self) -> Result<String, WorkerError> {
        let checked = self.check()?;
        Ok(self.id_of(&checked))
    }
}

impl WorkerContext {
    /// Uploads local files with the configured Usenet upload account(s) and
    /// returns the NZB in memory and writes the manifest to the output folder.
    /// Shares the transfer slots, schedule and quotas with coordinator jobs.
    pub async fn run_local(
        &self,
        job: &LocalJob,
        control: &TransferControl,
        observer: Option<Arc<RunObserver>>,
        max_attempts: u32,
    ) -> Result<LocalJobResult, WorkerError> {
        let r = self
            .run_local_inner(job, control, observer, max_attempts, None, None)
            .await;
        match &r {
            Ok(_) => self.status.clear_error(),
            Err(WorkerError::Transfer(TransferError::Cancelled)) => {}
            Err(_) if control.is_cancelled() => {}
            Err(e) => self.status.record_worker_error(e, false),
        }
        r
    }

    async fn run_local_inner(
        &self,
        job: &LocalJob,
        control: &TransferControl,
        observer: Option<Arc<RunObserver>>,
        max_attempts: u32,
        expected_id: Option<&str>,
        own_pause: Option<tokio::sync::watch::Receiver<bool>>,
    ) -> Result<LocalJobResult, WorkerError> {
        let checked = job.check()?;
        let job_id = job.id_of(&checked);
        if expected_id.is_some_and(|id| id != job_id) {
            return Err(invalid("local upload files changed since they were queued"));
        }
        let count = job.files.len();
        let progress: Vec<Arc<Progress>> =
            (0..count).map(|_| Arc::new(Progress::default())).collect();
        if let Some(o) = &observer {
            *o.progress.lock().unwrap() = progress.clone();
            *o.files.lock().unwrap() = job
                .files
                .iter()
                .zip(&checked)
                .map(|(f, c)| (f.name.clone(), Some(c.size)))
                .collect();
            o.queued.store(true, Ordering::Relaxed);
        }
        // Respect the simultaneous-transfer limit (queued until a slot frees).
        let _slot = tokio::select! {
            p = Arc::clone(&self.job_slots).acquire_owned() => p.map_err(|_| WorkerError::Other("worker shutting down".into()))?,
            _ = control.token().cancelled() => return Err(WorkerError::Transfer(TransferError::Cancelled)),
        };
        let _transfer = tokio::select! {
            guard = self.replica.begin_transfer() => guard,
            _ = control.token().cancelled() => return Err(WorkerError::Transfer(TransferError::Cancelled)),
        };
        if let Some(o) = &observer {
            o.queued.store(false, Ordering::Relaxed);
        }
        let from_usenet = downloads_from_usenet(job.remote.as_ref());
        let plan = self.plan_accounts_only(from_usenet, job.account.as_deref())?;
        let engine = self.engine(&plan, true, false)?;
        // A remote origin is opened once (AllDebrid links are unlocked again
        // on every attempt); its bytes are streamed, never written to disk.
        let remote = match &job.remote {
            Some(origin) => {
                if from_usenet {
                    // Idle upload sockets of a shared account first, so it
                    // never goes over its connection limit.
                    self.nntp_pool.close_all().await;
                }
                let wanted: Vec<&RemoteFileRef> =
                    job.files.iter().filter_map(|f| f.remote.as_ref()).collect();
                let fetch = plan.fetch.clone().unwrap_or(NzbFetch::SEQUENTIAL);
                Some(tokio::select! {
                    r = self.prepare_remote(origin, &wanted, fetch, max_attempts) => r?,
                    _ = control.token().cancelled() => return Err(WorkerError::Transfer(TransferError::Cancelled)),
                })
            }
            None => None,
        };

        let accounted = Arc::new(std::sync::Mutex::new((0u64, 0u64)));
        let started = std::time::Instant::now();
        let supervisor = self.spawn_supervisor(
            control.clone(),
            progress.clone(),
            Arc::clone(&accounted),
            own_pause,
        );
        let result = async {
            let mut attempt = 0;
            loop {
                let mut inputs: Vec<FileInput> = Vec::with_capacity(count);
                for (i, (f, c)) in job.files.iter().zip(&checked).enumerate() {
                    let source: Arc<dyn ByteSource> = match &remote {
                        Some(r) => self.with_retries(max_attempts, || r.open(i)).await?,
                        None => Arc::new(LocalFileSource::new(&f.path)),
                    };
                    inputs.push(FileInput {
                        file_id: stable_id(&[
                            "file",
                            &job_id,
                            &i.to_string(),
                            &f.name,
                            &c.size.to_string(),
                        ]),
                        job_id: job_id.clone(),
                        file_index: i,
                        file_count: count,
                        original_name: f.name.clone(),
                        path: f.folder.clone(),
                        size: c.size,
                        source,
                    });
                }
                match reborn_transfer::job::transfer_job_with_observer(
                    &engine, &job_id, inputs, control, &progress, None,
                )
                .await
                {
                    Ok(o) => return Ok(o),
                    Err(e) if e.is_account_problem() => {
                        return Err(WorkerError::AccountProblem(e.to_string()));
                    }
                    Err(e)
                        if e.is_retryable()
                            && attempt + 1 < max_attempts
                            && !control.is_cancelled() =>
                    {
                        attempt += 1;
                        tracing::warn!(attempt, error = %e, "local upload interrupted; resuming from checkpoint");
                        self.status
                            .record_worker_error(&WorkerError::Transfer(e), true);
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
        let mut outcome = result?;
        let dir = self.output_dir();
        let manifest_path = export_manifest(&dir, &job.title, &mut outcome.manifest)?;
        // A resumed job rebuilds the NZB from the same confirmed articles.
        // Keep its timestamp stable so the coordinator accepts a replay.
        for file in &mut outcome.nzb.files {
            file.date = outcome.manifest.created_at;
        }
        let xml = outcome
            .nzb
            .to_xml()
            .map_err(|e| WorkerError::Other(e.to_string()))?;
        Ok(LocalJobResult {
            job_id,
            manifest_path,
            nzb_xml: xml,
            outcome,
        })
    }
}

fn manifest_paths(dir: &Path, title: &str, job_id: &str) -> [PathBuf; 2] {
    let mut base = sanitize_file_name(title);
    if base.is_empty() {
        base = job_id.to_string();
    }
    [
        dir.join(format!("{base}.manifest.json")),
        dir.join(format!("{base} [{}].manifest.json", &job_id[..8])),
    ]
}

fn owned_manifest(path: &Path, job_id: &str) -> Option<Manifest> {
    std::fs::read(path)
        .ok()
        .and_then(|data| serde_json::from_slice::<Manifest>(&data).ok())
        .filter(|manifest| manifest.job_id == job_id)
}

fn export_manifest(
    dir: &Path,
    title: &str,
    manifest: &mut Manifest,
) -> Result<PathBuf, WorkerError> {
    static EXPORT: Mutex<()> = Mutex::new(());
    let _guard = EXPORT.lock().unwrap();
    let paths = manifest_paths(dir, title, &manifest.job_id);
    let previous = paths
        .iter()
        .find_map(|path| owned_manifest(path, &manifest.job_id).map(|previous| (path, previous)));
    let path = if let Some((path, previous)) = previous {
        manifest.created_at = previous.created_at;
        path
    } else {
        paths
            .iter()
            .find(|path| !path.exists())
            .ok_or_else(|| invalid("local upload manifest name already in use"))?
    };
    write_private(path, &serde_json::to_vec_pretty(manifest).unwrap())?;
    Ok(path.clone())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LocalUploadState {
    Queued,
    Running,
    Done,
    Failed,
    Cancelled,
    Duplicate,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LocalPublicationStatus {
    Submitted,
    Unsupported,
    Failed,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LocalUploadFileView {
    pub name: String,
    pub folder: Vec<String>,
    pub size: u64,
}

/// What the UI shows of a local upload. Paths are local to this computer.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LocalUploadView {
    pub id: String,
    pub title: String,
    /// Upload account chosen (`None` = all of them).
    pub account: Option<String>,
    pub files: Vec<LocalUploadFileView>,
    pub total_bytes: u64,
    pub state: LocalUploadState,
    pub progress: ProgressSnapshot,
    #[serde(default)]
    pub nzb_available: bool,
    pub manifest_path: Option<String>,
    #[serde(default)]
    pub coordinator: Option<LocalPublicationStatus>,
    pub error: Option<String>,
    pub warnings: Vec<String>,
    pub created_at: i64,
    pub finished_at: Option<i64>,
    /// Paused from «Subir» (its own pause, separate from «Colaborar»'s).
    #[serde(default)]
    pub paused: bool,
    /// `alldebrid` or `nzb` for a remote origin; `None` for local files.
    #[serde(default)]
    pub origin: Option<String>,
}

struct QueuedResult {
    result: Result<LocalJobResult, WorkerError>,
    coordinator: Option<LocalPublicationStatus>,
    warnings: Vec<String>,
    duplicate: bool,
}

fn local_share_target(ctx: &WorkerContext) -> Option<(String, Option<String>)> {
    let settings = &ctx.config.coordinator;
    settings
        .url
        .as_ref()
        .filter(|_| settings.enabled)
        .map(|url| (url.clone(), settings.worker_id.clone()))
}

enum DuplicateCheck {
    Unique,
    Duplicate,
    Unsupported,
    Failed,
}

async fn check_local_duplicate(
    ctx: &WorkerContext,
    client: &CoordinatorClient,
    job: &LocalJob,
    checked: &[Checked],
    control: &TransferControl,
) -> DuplicateCheck {
    use proto::DuplicateStatus;
    let mut request = proto::LocalDuplicateCheckRequest {
        scope: proto::LocalDuplicateScope::Local,
        files: checked
            .iter()
            .map(|file| proto::DuplicateCheckFile {
                size: file.size,
                sample_hash: None,
            })
            .collect(),
    };
    match client.check_local_duplicate(&request).await {
        Ok(Some(response)) if response.status == DuplicateStatus::Unique => {
            return DuplicateCheck::Unique;
        }
        Ok(Some(response)) if response.status == DuplicateStatus::NeedSamples => {}
        Ok(None) => return DuplicateCheck::Unsupported,
        _ => return DuplicateCheck::Failed,
    }

    let remote = match &job.remote {
        Some(origin) => {
            let wanted: Vec<&RemoteFileRef> =
                job.files.iter().filter_map(|f| f.remote.as_ref()).collect();
            match ctx
                .prepare_remote(origin, &wanted, NzbFetch::SEQUENTIAL, 2)
                .await
            {
                Ok(sources) => Some(sources),
                Err(_) => return DuplicateCheck::Failed,
            }
        }
        None => None,
    };
    for (i, (file, query)) in job.files.iter().zip(&mut request.files).enumerate() {
        let source: Arc<dyn ByteSource> = match &remote {
            Some(sources) => match sources.open(i).await {
                Ok(source) => source,
                Err(_) => return DuplicateCheck::Failed,
            },
            None => Arc::new(LocalFileSource::new(&file.path)),
        };
        query.sample_hash = compute_source_sample_hash(source.as_ref(), query.size, control).await;
        if query.sample_hash.is_none() {
            return DuplicateCheck::Failed;
        }
    }
    match client.check_local_duplicate(&request).await {
        Ok(Some(response)) if response.status == DuplicateStatus::Reused => {
            DuplicateCheck::Duplicate
        }
        Ok(Some(response)) if response.status == DuplicateStatus::Unique => DuplicateCheck::Unique,
        Ok(None) => DuplicateCheck::Unsupported,
        _ => DuplicateCheck::Failed,
    }
}

async fn submit_local(
    client: &CoordinatorClient,
    job: &LocalJob,
    uploaded: &mut LocalJobResult,
    control: &TransferControl,
) -> LocalPublicationStatus {
    let manifest = &uploaded.outcome.manifest;
    let title = sanitize_file_name(&job.title);
    let request = proto::LocalPublicationRequest {
        title: if title.is_empty() {
            uploaded.job_id.clone()
        } else {
            title
        },
        metadata: job.metadata.clone(),
        nzb_xml: std::mem::take(&mut uploaded.nzb_xml),
        confidence: proto::LocalPublicationConfidence::Unverified,
        manifest: proto::LocalPublicationManifest {
            format: manifest.format.clone(),
            job_id: manifest.job_id.clone(),
            created_at: manifest.created_at,
            files: manifest
                .files
                .iter()
                .zip(&uploaded.outcome.files)
                .map(|(file, outcome)| proto::LocalPublicationFile {
                    publish_name: file.publish_name.clone(),
                    original_name: file.original_name.clone(),
                    path: file.path.clone(),
                    size: file.size,
                    sha256: file.sha256.clone(),
                    sample_hash: outcome.record.sample_hash.clone(),
                    // MediaInfo's analysis, completed with what the
                    // transfer read from the headers
                    media_info: crate::coordinated::merge_media_info(
                        job.files
                            .iter()
                            .find(|f| f.name == file.original_name)
                            .and_then(|f| f.media_info.clone()),
                        crate::coordinated::proto_media_info(outcome),
                    ),
                })
                .collect(),
        },
    };
    let status = tokio::select! {
        biased;
        _ = control.token().cancelled() => LocalPublicationStatus::Failed,
        result = client.publish_local(&request) => match result {
            Ok(true) => LocalPublicationStatus::Submitted,
            Ok(false) => LocalPublicationStatus::Unsupported,
            Err(error) => {
                tracing::warn!(%error, "coordinator did not accept local publication");
                LocalPublicationStatus::Failed
            }
        },
    };
    if status != LocalPublicationStatus::Submitted {
        uploaded.nzb_xml = request.nzb_xml;
    }
    status
}

async fn run_queued(
    ctx: &WorkerContext,
    job: &LocalJob,
    control: &TransferControl,
    observer: &Arc<RunObserver>,
    expected_id: &str,
    share_allowed: bool,
    own_pause: tokio::sync::watch::Receiver<bool>,
) -> QueuedResult {
    let mut completion = QueuedResult {
        result: Err(TransferError::Cancelled.into()),
        coordinator: None,
        warnings: Vec::new(),
        duplicate: false,
    };
    let checked = match job.check() {
        Ok(checked) if job.id_of(&checked) == expected_id => checked,
        Ok(_) => {
            completion.result = Err(invalid("local upload files changed since they were queued"));
            return completion;
        }
        Err(error) => {
            completion.result = Err(error);
            return completion;
        }
    };
    let client = share_allowed.then(|| client_for(ctx)).transpose();
    if let Ok(Some(client)) = &client {
        // A fresh re-upload was asked for explicitly: republish even if the
        // catalog already has a copy.
        let already_posted = job.fresh.is_some()
            || manifest_paths(&ctx.output_dir(), &job.title, expected_id)
                .iter()
                .any(|path| owned_manifest(path, expected_id).is_some());
        if !already_posted {
            let check = tokio::select! {
                biased;
                _ = control.token().cancelled() => return completion,
                check = check_local_duplicate(ctx, client, job, &checked, control) => check,
            };
            match check {
                DuplicateCheck::Unique => {}
                DuplicateCheck::Duplicate => {
                    completion.duplicate = true;
                    return completion;
                }
                DuplicateCheck::Unsupported => completion
                    .warnings
                    .push("duplicate_check_unsupported".into()),
                DuplicateCheck::Failed => completion.warnings.push("duplicate_check_failed".into()),
            }
        }
    } else if client.is_err() {
        completion.warnings.push("duplicate_check_failed".into());
    }
    completion.result = ctx
        .run_local_inner(
            job,
            control,
            Some(observer.clone()),
            MAX_ATTEMPTS,
            Some(expected_id),
            Some(own_pause),
        )
        .await;
    match &completion.result {
        Ok(_) => ctx.status.clear_error(),
        Err(error) if !control.is_cancelled() => ctx.status.record_worker_error(error, false),
        Err(_) => {}
    }
    if share_allowed && let Ok(uploaded) = &mut completion.result {
        completion.coordinator = Some(match client {
            Ok(Some(client)) if client.still_authorized(ctx) => {
                submit_local(&client, job, uploaded, control).await
            }
            _ => LocalPublicationStatus::Failed,
        });
    }
    completion
}

#[derive(Serialize, Deserialize)]
struct StoredEntry {
    job: LocalJob,
    view: LocalUploadView,
    #[serde(default)]
    share_target: Option<(String, Option<String>)>,
}

struct Entry {
    job: LocalJob,
    view: LocalUploadView,
    share_target: Option<(String, Option<String>)>,
    observer: Arc<RunObserver>,
    control: TransferControl,
    /// This upload's own pause (mirrors `view.paused`), read by its supervisor.
    pause: tokio::sync::watch::Sender<bool>,
    preserve_on_cancel: bool,
    task_running: bool,
    /// NZB XML is intentionally memory-only; it is never part of StoredEntry.
    nzb_xml: Option<String>,
}

impl Entry {
    fn active(&self) -> bool {
        matches!(
            self.view.state,
            LocalUploadState::Queued | LocalUploadState::Running
        )
    }

    fn snapshot(&self) -> LocalUploadView {
        let mut v = self.view.clone();
        if self.active() {
            v.progress = self.observer.totals();
            v.state = if self.observer.queued.load(Ordering::Relaxed) {
                LocalUploadState::Queued
            } else {
                LocalUploadState::Running
            };
        }
        v
    }
}

/// The list of local uploads. `default()` is intentionally in-memory for
/// standalone callers and tests; desktop services use `open` for durable state.
#[derive(Default)]
pub struct LocalUploads {
    entries: Mutex<Vec<Entry>>,
    persistence: Option<PathBuf>,
}

impl LocalUploads {
    /// Opens the durable queue, restoring queued/running jobs as queued. A
    /// stored job is restored only if its current files still produce its id.
    pub fn open(path: impl Into<PathBuf>) -> Result<Self, WorkerError> {
        let path = path.into();
        let stored: Vec<StoredEntry> = match std::fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map_err(|e| invalid(format!("could not read local upload queue: {e}")))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(invalid(format!("could not read local upload queue: {e}"))),
        };
        let mut entries = Vec::new();
        for mut item in stored {
            // XML is ephemeral; completed history survives moved or changed sources.
            item.view.nzb_available = false;
            if matches!(
                item.view.state,
                LocalUploadState::Queued | LocalUploadState::Running
            ) && item.job.job_id().ok().as_deref() != Some(item.view.id.as_str())
            {
                item.view.state = LocalUploadState::Failed;
                item.view.error = Some(
                    "local upload files are missing or changed; checkpoints were not resumed"
                        .into(),
                );
                item.view.finished_at = Some(jiff::Timestamp::now().as_second());
            }
            if matches!(
                item.view.state,
                LocalUploadState::Queued | LocalUploadState::Running
            ) {
                item.view.state = LocalUploadState::Queued;
                item.view.finished_at = None;
                item.view.error = None;
            }
            entries.push(Self::entry_from(item.job, item.view, item.share_target));
        }
        let uploads = Self {
            entries: Mutex::new(entries),
            persistence: Some(path),
        };
        uploads.persist_locked(&uploads.entries.lock().unwrap())?;
        Ok(uploads)
    }

    fn entry_from(
        job: LocalJob,
        view: LocalUploadView,
        share_target: Option<(String, Option<String>)>,
    ) -> Entry {
        let observer = Arc::new(RunObserver::default());
        observer
            .queued
            .store(view.state == LocalUploadState::Queued, Ordering::Relaxed);
        let paused = view.paused;
        Entry {
            job,
            view,
            share_target,
            observer,
            control: TransferControl::new(),
            pause: tokio::sync::watch::Sender::new(paused),
            preserve_on_cancel: false,
            task_running: false,
            nzb_xml: None,
        }
    }

    fn persist_locked(&self, entries: &[Entry]) -> Result<(), WorkerError> {
        let Some(path) = &self.persistence else {
            return Ok(());
        };
        let stored: Vec<_> = entries
            .iter()
            .map(|e| StoredEntry {
                job: e.job.clone(),
                view: e.snapshot(),
                share_target: e.share_target.clone(),
            })
            .collect();
        let bytes = serde_json::to_vec_pretty(&stored)
            .map_err(|e| invalid(format!("could not encode local upload queue: {e}")))?;
        write_private(path, &bytes)
            .map_err(|e| invalid(format!("could not save local upload queue: {e}")))
    }

    /// Starts every restored queued upload exactly once.
    pub fn resume_pending(self: &Arc<Self>, ctx: Arc<WorkerContext>) {
        let jobs = {
            let entries = self.entries.lock().unwrap();
            entries
                .iter()
                .filter(|e| e.view.state == LocalUploadState::Queued)
                .map(|e| e.view.id.clone())
                .collect::<Vec<_>>()
        };
        for id in jobs {
            self.spawn_job(ctx.clone(), id);
        }
    }

    fn spawn_job(self: &Arc<Self>, ctx: Arc<WorkerContext>, id: String) {
        let (job, control, observer, share_allowed, own_pause) = {
            let mut entries = self.entries.lock().unwrap();
            let Some(e) = entries.iter_mut().find(|e| {
                e.view.id == id && e.view.state == LocalUploadState::Queued && !e.task_running
            }) else {
                return;
            };
            e.view.state = LocalUploadState::Running;
            e.observer.queued.store(false, Ordering::Relaxed);
            e.task_running = true;
            let job = e.job.clone();
            let control = e.control.clone();
            let observer = Arc::clone(&e.observer);
            let own_pause = e.pause.subscribe();
            let share_allowed = e
                .share_target
                .as_ref()
                .is_some_and(|target| local_share_target(&ctx).as_ref() == Some(target));
            if let Err(error) = self.persist_locked(&entries) {
                tracing::warn!(error = %reborn_core::redact(&error.to_string()), "could not persist local upload start");
            }
            (job, control, observer, share_allowed, own_pause)
        };
        let me = Arc::clone(self);
        tokio::spawn(async move {
            let result = run_queued(
                &ctx,
                &job,
                &control,
                &observer,
                &id,
                share_allowed,
                own_pause,
            )
            .await;
            // In Reborn now (published, or the catalog already had it): the
            // request site closes the requests it answers.
            let in_reborn = result.duplicate
                || (result.result.is_ok()
                    && matches!(result.coordinator, Some(LocalPublicationStatus::Submitted)));
            me.finish(&id, &observer, result);
            if in_reborn && let Some(m) = &job.metadata {
                crate::requests::report_in_background(&ctx, m);
            }
        });
    }

    /// Queues `job` on `ctx` and returns its id.
    pub fn start(
        self: &Arc<Self>,
        ctx: Arc<WorkerContext>,
        job: LocalJob,
    ) -> Result<String, WorkerError> {
        let uploads = ctx.config.upload_profiles();
        if uploads.is_empty() {
            return Err(WorkerError::NotConfigured("Usenet upload profile".into()));
        }
        if let Some(a) = &job.account
            && !uploads.iter().any(|p| &p.name == a)
        {
            return Err(WorkerError::NotConfigured(format!(
                "Usenet upload profile '{a}'"
            )));
        }
        let checked = job.check()?;
        let id = job.id_of(&checked);
        let mut entries = self.entries.lock().unwrap();
        if entries
            .iter()
            .any(|e| e.view.id == id && (e.active() || e.task_running))
        {
            return Err(invalid("already_uploading"));
        }
        let replaced = entries
            .iter()
            .position(|e| e.view.id == id)
            .map(|i| entries.remove(i));
        let observer = Arc::new(RunObserver::default());
        observer.queued.store(true, Ordering::Relaxed);
        let control = TransferControl::new();
        entries.push(Entry {
            job: job.clone(),
            share_target: local_share_target(&ctx),
            view: LocalUploadView {
                id: id.clone(),
                title: job.title.clone(),
                account: job.account.clone(),
                files: job
                    .files
                    .iter()
                    .zip(&checked)
                    .map(|(f, c)| LocalUploadFileView {
                        name: f.name.clone(),
                        folder: f.folder.clone(),
                        size: c.size,
                    })
                    .collect(),
                total_bytes: checked.iter().map(|c| c.size).sum(),
                state: LocalUploadState::Queued,
                progress: ProgressSnapshot::default(),
                nzb_available: false,
                manifest_path: None,
                coordinator: None,
                error: None,
                warnings: Vec::new(),
                created_at: jiff::Timestamp::now().as_second(),
                finished_at: None,
                paused: false,
                origin: job.remote.as_ref().map(|o| o.kind().to_string()),
            },
            observer,
            control,
            pause: tokio::sync::watch::Sender::new(false),
            preserve_on_cancel: false,
            task_running: false,
            nzb_xml: None,
        });
        if let Err(e) = self.persist_locked(&entries) {
            entries.pop();
            if let Some(old) = replaced {
                entries.push(old);
            }
            return Err(e);
        }
        drop(replaced);
        drop(entries);
        self.spawn_job(ctx, id.clone());
        Ok(id)
    }

    /// The job of the finished upload `id`, ready to be queued again from
    /// scratch: it gets a new id, so the previous checkpoints (kept for up to
    /// 72 h) are not reused and every article is posted again. The previous
    /// entry stays in the list.
    pub fn fresh_job(&self, id: &str) -> Result<LocalJob, WorkerError> {
        let entries = self.entries.lock().unwrap();
        let e = entries
            .iter()
            .find(|e| e.view.id == id)
            .ok_or_else(|| invalid("not_in_list"))?;
        let busy = |job: &LocalJob| {
            entries.iter().any(|o| {
                (o.active() || o.task_running)
                    && o.job.remote == job.remote
                    && o.job
                        .files
                        .iter()
                        .map(|f| (&f.path, &f.remote))
                        .eq(job.files.iter().map(|f| (&f.path, &f.remote)))
            })
        };
        if e.active() || e.task_running || busy(&e.job) {
            return Err(invalid("already_uploading"));
        }
        let mut job = e.job.clone();
        let now = jiff::Timestamp::now().as_nanosecond().to_string();
        job.fresh = Some(stable_id(&["fresh", id, &now]));
        Ok(job)
    }

    fn finish(&self, id: &str, observer: &RunObserver, queued: QueuedResult) {
        let mut entries = self.entries.lock().unwrap();
        let Some(index) = entries
            .iter()
            .position(|e| e.view.id == id && std::ptr::eq(e.observer.as_ref(), observer))
        else {
            return;
        };
        let e = &mut entries[index];
        e.task_running = false;
        e.view.progress = observer.totals();
        e.view.coordinator = queued.coordinator;
        e.view.warnings = queued.warnings;
        if e.preserve_on_cancel
            && (e.control.is_cancelled()
                || queued
                    .result
                    .as_ref()
                    .err()
                    .is_some_and(|x| matches!(x, WorkerError::Transfer(TransferError::Cancelled))))
        {
            e.view.state = LocalUploadState::Queued;
            e.view.finished_at = None;
            e.view.error = None;
            e.preserve_on_cancel = false;
        } else if e.view.state == LocalUploadState::Cancelled && e.control.is_cancelled() {
            // A transfer can complete concurrently with a user cancellation;
            // the persisted terminal choice wins over its late result.
        } else {
            e.view.finished_at = Some(jiff::Timestamp::now().as_second());
            if queued.duplicate {
                e.view.state = LocalUploadState::Duplicate;
                e.view.error = None;
            } else {
                match queued.result {
                    Ok(mut res) => {
                        e.view.state = LocalUploadState::Done;
                        e.view.manifest_path = Some(res.manifest_path.display().to_string());
                        e.view.nzb_available =
                            res.nzb_xml.len() <= MAX_NZB_CACHE_BYTES && !res.nzb_xml.is_empty();
                        e.nzb_xml = e
                            .view
                            .nzb_available
                            .then(|| std::mem::take(&mut res.nzb_xml));
                        e.view.warnings.extend(res.outcome.warnings);
                    }
                    Err(WorkerError::Transfer(TransferError::Cancelled)) => {
                        e.view.state = LocalUploadState::Cancelled
                    }
                    Err(_) if e.control.is_cancelled() => {
                        e.view.state = LocalUploadState::Cancelled
                    }
                    Err(err) => {
                        e.view.state = LocalUploadState::Failed;
                        e.view.error = Some(reborn_core::redact(&err.to_string()));
                    }
                }
            }
        }
        // Keep only recent XML under one global byte budget.
        let mut cached = 0usize;
        for entry in entries.iter_mut().rev() {
            if let Some(xml) = &entry.nzb_xml {
                if cached.saturating_add(xml.len()) <= MAX_NZB_CACHE_BYTES {
                    cached += xml.len();
                } else {
                    entry.nzb_xml = None;
                    entry.view.nzb_available = false;
                }
            }
        }
        // Bound finished history without ever evicting active work.
        let finished = entries.iter().filter(|entry| !entry.active()).count();
        if finished > MAX_FINISHED {
            let mut extra = finished - MAX_FINISHED;
            entries.retain(|entry| {
                if extra > 0 && !entry.active() {
                    extra -= 1;
                    false
                } else {
                    true
                }
            });
        }
        if let Err(error) = self.persist_locked(&entries) {
            tracing::warn!(error = %reborn_core::redact(&error.to_string()), "could not persist local upload completion");
        }
    }

    /// Newest first.
    pub fn list(&self) -> Vec<LocalUploadView> {
        self.entries
            .lock()
            .unwrap()
            .iter()
            .rev()
            .map(Entry::snapshot)
            .collect()
    }

    /// Returns XML retained in memory after upload; it is never read from or
    /// written to disk by the local upload queue.
    pub fn nzb(&self, id: &str) -> Option<String> {
        self.entries
            .lock()
            .unwrap()
            .iter()
            .find(|e| e.view.id == id)?
            .nzb_xml
            .clone()
    }

    /// Pauses or resumes one active upload. Only «Subir»'s own pause: the
    /// worker's pause («Colaborar») does not touch these uploads, while the
    /// global schedule, quotas and breaks still do.
    pub fn set_paused(&self, id: &str, paused: bool) -> bool {
        let mut entries = self.entries.lock().unwrap();
        let Some(index) = entries.iter().position(|e| e.view.id == id && e.active()) else {
            return false;
        };
        let old = entries[index].view.paused;
        entries[index].view.paused = paused;
        if let Err(error) = self.persist_locked(&entries) {
            entries[index].view.paused = old;
            tracing::warn!(error = %reborn_core::redact(&error.to_string()), "could not persist local upload pause");
            return false;
        }
        entries[index].pause.send_replace(paused);
        true
    }

    pub fn cancel(&self, id: &str) -> bool {
        let mut entries = self.entries.lock().unwrap();
        let Some(index) = entries.iter().position(|e| e.view.id == id && e.active()) else {
            return false;
        };
        let old = entries[index].view.state;
        let old_finished = entries[index].view.finished_at;
        entries[index].view.state = LocalUploadState::Cancelled;
        entries[index].view.finished_at = Some(jiff::Timestamp::now().as_second());
        if let Err(error) = self.persist_locked(&entries) {
            entries[index].view.state = old;
            entries[index].view.finished_at = old_finished;
            tracing::warn!(error = %reborn_core::redact(&error.to_string()), "could not persist local upload cancellation");
            return false;
        }
        let e = &entries[index];
        e.control.cancel();
        true
    }

    pub fn dismiss(&self, id: &str) -> bool {
        let mut entries = self.entries.lock().unwrap();
        let Some(index) = entries
            .iter()
            .position(|e| e.view.id == id && !e.active() && !e.task_running)
        else {
            return false;
        };
        let removed = entries.remove(index);
        if let Err(error) = self.persist_locked(&entries) {
            entries.insert(index, removed);
            tracing::warn!(error = %reborn_core::redact(&error.to_string()), "could not persist local upload dismissal");
            return false;
        }
        true
    }

    /// Persists active work as queued before stopping it, so restart can resume.
    pub fn preserve_for_restart(&self) {
        let mut entries = self.entries.lock().unwrap();
        for e in entries.iter_mut().filter(|e| e.active()) {
            e.view.state = LocalUploadState::Queued;
            e.view.finished_at = None;
            e.observer.queued.store(true, Ordering::Relaxed);
            e.preserve_on_cancel = true;
        }
        match self.persist_locked(&entries) {
            Ok(()) => {
                for e in entries.iter() {
                    if e.preserve_on_cancel {
                        e.control.cancel();
                    }
                }
            }
            Err(error) => {
                tracing::warn!(error = %reborn_core::redact(&error.to_string()), "could not persist local uploads during shutdown");
                for e in entries.iter() {
                    if e.preserve_on_cancel {
                        e.control.cancel();
                    }
                }
            }
        }
    }

    /// Compatibility helper for callers that explicitly want cancellation.
    pub fn cancel_all(&self) {
        for e in self.entries.lock().unwrap().iter() {
            if e.active() {
                e.control.cancel();
            }
        }
    }

    pub async fn wait_idle(&self, timeout: Duration) -> bool {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            if !self.entries.lock().unwrap().iter().any(Entry::active) {
                return true;
            }
            if tokio::time::Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// Waits for active task futures to settle during graceful shutdown.
    /// Queued records intentionally remain active for restart after this ends.
    pub async fn wait_stopped(&self, timeout: Duration) -> bool {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            if !self.entries.lock().unwrap().iter().any(|e| e.task_running) {
                return true;
            }
            if tokio::time::Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(dir: &Path, name: &str, bytes: &[u8]) -> PathBuf {
        let p = dir.join(name);
        std::fs::write(&p, bytes).unwrap();
        p
    }

    #[test]
    fn jobs_saved_before_remote_origins_still_load() {
        let saved = r#"{"title":"Old","files":[{"path":"/x/a.mkv","name":"a.mkv","folder":[]}],"account":null,"metadata":null}"#;
        let job: LocalJob = serde_json::from_str(saved).unwrap();
        assert!(job.remote.is_none() && job.files[0].remote.is_none());
        // and a local job is saved without the new fields
        let again = serde_json::to_string(&job).unwrap();
        assert!(!again.contains("remote"));
    }

    #[test]
    fn remote_jobs_take_sizes_from_the_listing_and_need_every_file_remote() {
        use crate::local_remote::{RemoteFileRef, RemoteOrigin};
        let file = |name: &str, size| LocalFile {
            path: PathBuf::new(),
            name: name.into(),
            folder: vec![],
            remote: Some(RemoteFileRef {
                index: 0,
                name: "orig.mkv".into(),
                path: vec![],
                size,
                source_file_id: None,
                archive: None,
            }),
            media_info: None,
        };
        let job = LocalJob {
            title: "Movie".into(),
            files: vec![file("Movie.mkv", 42)],
            account: None,
            metadata: None,
            fresh: None,
            remote: Some(RemoteOrigin::AllDebrid {
                link: "https://hoster.example/a".into(),
            }),
        };
        let id = job.job_id().unwrap();
        // another link is another job
        let mut other = job.clone();
        other.remote = Some(RemoteOrigin::AllDebrid {
            link: "https://hoster.example/b".into(),
        });
        assert_ne!(other.job_id().unwrap(), id);
        // empty, or a remote file in a local job, is refused
        assert!(
            LocalJob {
                files: vec![file("Movie.mkv", 0)],
                ..job.clone()
            }
            .job_id()
            .is_err()
        );
        assert!(
            LocalJob {
                remote: None,
                ..job.clone()
            }
            .job_id()
            .is_err()
        );
    }

    #[test]
    fn checks_names_and_paths() {
        let dir = tempfile::tempdir().unwrap();
        let a = file(dir.path(), "a.mkv", b"abc");
        let ok = LocalJob {
            title: "Dark (2017) S02E08".into(),
            files: vec![LocalFile {
                path: a.clone(),
                name: "Dark (2017) S02E08.mkv".into(),
                folder: vec!["Dark (2017)".into(), "Temporada 2".into()],
                remote: None,
                media_info: None,
            }],
            account: None,
            metadata: None,
            fresh: None,
            remote: None,
        };
        let id = ok.job_id().unwrap();
        assert_eq!(id, ok.job_id().unwrap(), "stable");
        // another account is another job (checkpoints are per server)
        let mut other = ok.clone();
        other.account = Some("main".into());
        assert_ne!(other.job_id().unwrap(), id);
        // a fresh re-upload is another job too (no checkpoint reuse)
        let mut fresh = ok.clone();
        fresh.fresh = Some("nonce".into());
        assert_ne!(fresh.job_id().unwrap(), id);
        assert_eq!(fresh.job_id().unwrap(), fresh.job_id().unwrap(), "stable");
        let bad = |f: fn(&mut LocalJob)| {
            let mut j = ok.clone();
            f(&mut j);
            j.job_id().is_err()
        };
        assert!(bad(|j| j.files.clear()));
        assert!(bad(|j| j.files[0].name = "../x.mkv".into()));
        assert!(bad(|j| j.files[0].folder = vec!["..".into()]));
        assert!(bad(|j| j.files[0].path = "relative.mkv".into()));
        assert!(bad(|j| j.files[0].path = "/nope/missing.mkv".into()));
        assert!(bad(|j| {
            let f = j.files[0].clone();
            j.files.push(f);
        }));
        // a different file content (size) gives a different id
        std::fs::write(&a, b"abcd").unwrap();
        assert_ne!(ok.job_id().unwrap(), id);
    }

    #[test]
    fn export_keeps_other_jobs_files() {
        let dir = tempfile::tempdir().unwrap();
        let m = |job: &str, created_at| Manifest {
            format: reborn_transfer::naming::MANIFEST_FORMAT.into(),
            job_id: job.into(),
            created_at,
            files: vec![],
        };
        let m1 = export_manifest(dir.path(), "Film: (2020)", &mut m("aaaaaaaaaaaa", 100)).unwrap();
        assert_eq!(m1.file_name().unwrap(), "Film_ (2020).manifest.json");
        // The same job keeps both the manifest path and the publication timestamp.
        let mut replay = m("aaaaaaaaaaaa", 200);
        let again = export_manifest(dir.path(), "Film: (2020)", &mut replay).unwrap();
        assert_eq!(again, m1);
        assert_eq!(replay.created_at, 100);
        // another job with the same title gets its own name
        let m2 = export_manifest(dir.path(), "Film: (2020)", &mut m("bbbbbbbbbbbb", 200)).unwrap();
        assert_eq!(
            m2.file_name().unwrap(),
            "Film_ (2020) [bbbbbbbb].manifest.json"
        );
    }
}

#[cfg(test)]
mod persistence_tests {
    use super::*;

    fn queued_job(path: &Path) -> LocalJob {
        std::fs::write(path, b"sample bytes").unwrap();
        LocalJob {
            title: "Sample".into(),
            files: vec![LocalFile {
                path: path.into(),
                name: "sample.mkv".into(),
                folder: vec![],
                remote: None,
                media_info: None,
            }],
            account: None,
            metadata: None,
            fresh: None,
            remote: None,
        }
    }

    fn view(job: &LocalJob, state: LocalUploadState) -> LocalUploadView {
        let checked = job.check().unwrap();
        LocalUploadView {
            id: job.id_of(&checked),
            title: job.title.clone(),
            account: job.account.clone(),
            files: job
                .files
                .iter()
                .zip(&checked)
                .map(|(f, c)| LocalUploadFileView {
                    name: f.name.clone(),
                    folder: f.folder.clone(),
                    size: c.size,
                })
                .collect(),
            total_bytes: checked.iter().map(|c| c.size).sum(),
            state,
            progress: ProgressSnapshot::default(),
            nzb_available: false,
            manifest_path: None,
            coordinator: None,
            error: None,
            warnings: vec![],
            paused: false,
            origin: None,
            created_at: 1,
            finished_at: None,
        }
    }

    #[test]
    fn restores_active_jobs_but_never_persists_nzb_xml_or_resurrects_cancelled_jobs() {
        let dir = tempfile::tempdir().unwrap();
        let active_path = dir.path().join("active.mkv");
        let cancelled_path = dir.path().join("cancelled.mkv");
        let active_job = queued_job(&active_path);
        let cancelled_job = queued_job(&cancelled_path);
        let queue_path = dir.path().join("queue.json");
        let uploads = LocalUploads::open(&queue_path).unwrap();
        {
            let mut entries = uploads.entries.lock().unwrap();
            let mut active = LocalUploads::entry_from(
                active_job.clone(),
                view(&active_job, LocalUploadState::Running),
                None,
            );
            active.nzb_xml = Some("secret NZB XML".into());
            active.view.nzb_available = true;
            entries.push(active);
            entries.push(LocalUploads::entry_from(
                cancelled_job.clone(),
                view(&cancelled_job, LocalUploadState::Cancelled),
                None,
            ));
            uploads.persist_locked(&entries).unwrap();
        }
        let bytes = std::fs::read_to_string(&queue_path).unwrap();
        assert!(!bytes.contains("secret NZB XML"));

        let restored = LocalUploads::open(&queue_path).unwrap();
        let active_id = active_job.job_id().unwrap();
        let cancelled_id = cancelled_job.job_id().unwrap();
        let list = restored.list();
        assert_eq!(
            list.iter().find(|v| v.id == active_id).unwrap().state,
            LocalUploadState::Queued
        );
        assert!(
            !list
                .iter()
                .find(|v| v.id == active_id)
                .unwrap()
                .nzb_available
        );
        assert_eq!(
            list.iter().find(|v| v.id == cancelled_id).unwrap().state,
            LocalUploadState::Cancelled
        );
        assert!(restored.nzb(&active_id).is_none());

        std::fs::write(&active_path, b"changed length").unwrap();
        let after_change = LocalUploads::open(&queue_path).unwrap();
        let changed_list = after_change.list();
        let changed = changed_list.iter().find(|v| v.id == active_id).unwrap();
        assert_eq!(changed.state, LocalUploadState::Failed);
        assert!(
            changed
                .error
                .as_deref()
                .is_some_and(|e| e.contains("changed"))
        );
        assert_eq!(
            after_change
                .list()
                .iter()
                .find(|v| v.id == cancelled_id)
                .unwrap()
                .state,
            LocalUploadState::Cancelled
        );
    }
}
