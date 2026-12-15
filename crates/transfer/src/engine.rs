//! Streaming transfer of one file: source → segments → yEnc → NNTP.
//!
//! ```text
//!            ┌────────── memory budget (semaphore, bytes) ──────────┐
//! source ──▶ reader ──(bounded queue)──▶ poster × N ──▶ NNTP server │
//!   (HTTP)    │ SHA-256, CRC32           │ yEnc + POST/STAT          │
//!             │ plans Message-ID in DB   │ confirms segment in DB    │
//!             └──────────▶ collector ◀───┘ advances contiguous checkpoint
//! ```
//!
//! * Memory: each segment in flight holds a permit worth its raw bytes plus
//!   its worst-case encoded size; the reader blocks when the budget is used
//!   (backpressure all the way to the TCP socket of the download).
//! * Ordering: segments may be confirmed out of order; the checkpoint only
//!   advances over the contiguous confirmed prefix, together with the hash
//!   states of exactly that prefix.
//! * Exactly-once is *not* guaranteed by NNTP. We get "at most one article
//!   per Message-ID" because IDs are planned and persisted before posting
//!   and re-posts reuse them (servers reject duplicate IDs), and ambiguous
//!   outcomes are reconciled with `STAT`. See docs/architecture.md.

use crate::checkpoint::{
    CheckpointStore, FileRecord, FileStatus, Par2SetRecord, Par2SetState, PosterIdentity,
    SegmentRecord, StoreError,
};
use crate::control::{Progress, TransferControl};
use crate::limiter::Limits;
use crate::naming;
use crate::pool::NntpPool;
use crate::split::{ConnectionSplit, LimitPermit};
use bytes::{Buf, Bytes};
use futures::StreamExt;
use reborn_core::{ResumableSha256, SampleHasher, Sha256State};
use reborn_media::MediaProbeInfo;
use reborn_media::probe::StreamProbe;
use reborn_nntp::{Article, NntpConfig, NntpConnection, NntpError};
use reborn_nzb::{NzbFile, Segment};
use reborn_obfuscate::{MediaSanitizer, ObfuscationConfig};
use reborn_par2::{Par2Config, Par2Plan, Par2Volume, StreamingPar2};
use reborn_providers::{ByteSource, NameHints, OpenedStream, SourceError, Validators};
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};
use tokio::sync::{Mutex as AsyncMutex, OwnedSemaphorePermit, Semaphore, mpsc};
use tokio_util::sync::CancellationToken;

pub const DEFAULT_SEGMENT_SIZE: u64 = 716_800;
pub const DEFAULT_BUFFER_BUDGET: u64 = 64 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct EngineConfig {
    pub segment_size: u64,
    /// Upper bound for segment buffers (raw + encoded) held in RAM.
    pub buffer_budget: u64,
    pub nntp_connections: usize,
    pub newsgroups: Vec<String>,
    // There is deliberately no `From:` or Message-ID domain setting: each
    // job gets a random [`PosterIdentity`] (D32).
    pub max_post_attempts: u32,
    pub max_source_reopens: u32,
    pub line_len: usize,
    pub backoff_base: Duration,
    pub backoff_max: Duration,
    /// Shares `nntp_connections` with a download that also uses the Usenet
    /// account (NZB sources): only `split.upload` posters run at a time.
    pub split: Option<Arc<ConnectionSplit>>,
    /// Per-article header obfuscation and streaming container sanitization.
    pub obfuscation: ObfuscationConfig,
    /// Streaming PAR 2.0 recovery volume generation (zero-disk, bounded RAM).
    pub par2: Par2Config,
}

impl Default for EngineConfig {
    fn default() -> Self {
        Self {
            segment_size: DEFAULT_SEGMENT_SIZE,
            buffer_budget: DEFAULT_BUFFER_BUDGET,
            nntp_connections: 4,
            newsgroups: vec![],
            max_post_attempts: 6,
            max_source_reopens: 5,
            line_len: reborn_yenc::DEFAULT_LINE_LEN,
            backoff_base: Duration::from_secs(1),
            backoff_max: Duration::from_secs(60),
            split: None,
            obfuscation: ObfuscationConfig::default(),
            par2: Par2Config::default(),
        }
    }
}

impl EngineConfig {
    /// Budget permits (KiB) one in-flight segment costs.
    fn segment_cost_kib(&self) -> u32 {
        let seg = self.segment_size as usize;
        (((seg + reborn_yenc::encoded_len_bound(seg, self.line_len)) / 1024) + 1) as u32
    }

    /// Minimum `buffer_budget` (bytes) required so all `nntp_connections`
    /// posters plus a modest read-ahead cushion can stay fed simultaneously.
    pub fn recommended_buffer_budget(&self) -> u64 {
        let per_seg = self.segment_cost_kib() as u64 * 1024;
        let in_flight = (self.nntp_connections as u64).saturating_add(8);
        per_seg.saturating_mul(in_flight)
    }

    pub fn validate(&self) -> Result<(), TransferError> {
        let cfg = |m: &str| Err(TransferError::Config(m.to_string()));
        if self.segment_size < 1024 || self.segment_size > 16 * 1024 * 1024 {
            return cfg("segment size must be between 1 KiB and 16 MiB");
        }
        if self.nntp_connections == 0 || self.nntp_connections > 100 {
            return cfg("NNTP connections must be between 1 and 100");
        }
        if let Some(split) = &self.split
            && split.total() != self.nntp_connections
        {
            return cfg("connection split must cover exactly the NNTP connections");
        }
        if self.newsgroups.is_empty() {
            return cfg("at least one newsgroup is required");
        }
        let need = self.segment_cost_kib() as u64 * 1024 * 2;
        if self.buffer_budget < need {
            return Err(TransferError::Config(format!(
                "buffer budget too small: need at least {} for this segment size",
                reborn_core::ByteSize(need)
            )));
        }
        self.par2.validate().map_err(TransferError::Config)?;
        Ok(())
    }
}

#[derive(Debug, thiserror::Error)]
pub enum TransferError {
    #[error("source: {0}")]
    Source(#[from] SourceError),
    #[error("usenet: {0}")]
    Nntp(#[from] NntpError),
    #[error("source content changed: {0}")]
    SourceChanged(String),
    #[error("source ended early: expected {expected} bytes, got {got}")]
    Truncated { expected: u64, got: u64 },
    #[error("cancelled")]
    Cancelled,
    #[error("checkpoint store: {0}")]
    Store(#[from] StoreError),
    #[error("configuration: {0}")]
    Config(String),
    #[error("internal error: {0}")]
    Internal(String),
}

impl TransferError {
    /// Must stop the worker and ask the user to act (credentials, account).
    pub fn is_account_problem(&self) -> bool {
        match self {
            TransferError::Source(e) => e.is_account_problem(),
            TransferError::Nntp(e) => e.is_account_problem(),
            _ => false,
        }
    }

    /// Can never succeed, on this worker or any other (content gone).
    pub fn is_permanent(&self) -> bool {
        matches!(self, TransferError::Source(e) if e.is_permanent())
    }

    /// May succeed later from the checkpoint (network, rate limits, expiry).
    pub fn is_retryable(&self) -> bool {
        match self {
            TransferError::Source(e) => e.is_transient() || matches!(e, SourceError::Expired),
            TransferError::Nntp(e) => e.is_transient(),
            TransferError::Truncated { .. } => true,
            _ => false,
        }
    }
}

/// One file to transfer.
pub struct FileInput {
    /// Stable identifier: the same logical file must always get the same id
    /// so that retries reuse names and Message-IDs.
    pub file_id: String,
    pub job_id: String,
    pub file_index: usize,
    pub file_count: usize,
    pub original_name: String,
    pub path: Vec<String>,
    pub size: u64,
    pub source: Arc<dyn ByteSource>,
}

#[derive(Debug, Clone)]
pub struct FileOutcome {
    pub record: FileRecord,
    pub nzb_file: NzbFile,
    /// Segments posted in this run.
    pub posted: u64,
    /// Segments already confirmed in an earlier run (not re-posted).
    pub skipped: u64,
    /// Streaming PAR 2.0 volumes produced during this run (empty if PAR2 is
    /// disabled, the file was already complete, or resumed mid-file via Range).
    pub par2_volumes: Vec<Par2Volume>,
    /// `true` if PAR2 was enabled for this file but had to be skipped (e.g.
    /// mid-file HTTP Range resume).
    pub par2_skipped: bool,
    /// `true` if `par2.max_ram_bytes` capped recovery below the requested %.
    pub par2_capped: bool,
    /// Technical container header metadata extracted in streaming (before
    /// container sanitization), if the file was a Matroska/WebM or MP4/MOV.
    pub media_info: Option<MediaProbeInfo>,
}

pub struct Engine {
    pub cfg: EngineConfig,
    /// First upload account (kept for callers that need one server).
    pub nntp: NntpConfig,
    /// Every upload account with the posters it gets (sums to
    /// `cfg.nntp_connections`).
    pub accounts: Vec<PostAccount>,
    pub store: CheckpointStore,
    pub limits: Arc<Limits>,
    /// Persistent pool of authenticated NNTP connections reused across files
    /// (including PAR2 volumes) and across jobs when shared by the caller.
    pub pool: Arc<NntpPool>,
    shared_pool: bool,
    conn_gate: Option<Arc<Semaphore>>,
}

/// How a file is posted: a data file from a source, or an in-memory PAR2
/// volume with a fixed name and its own upload counter.
struct FileMode {
    publish_name: Option<String>,
    allow_par2: bool,
    upload_sink: Option<Arc<Progress>>,
    on_prefetch: Option<crate::job::OnFinalize>,
    on_read_done: Option<crate::job::OnFinalize>,
}

impl FileMode {
    const DATA: FileMode = FileMode {
        publish_name: None,
        allow_par2: true,
        upload_sink: None,
        on_prefetch: None,
        on_read_done: None,
    };
}

/// One Usenet account used for posting and how many posters it gets.
#[derive(Debug, Clone)]
pub struct PostAccount {
    pub nntp: NntpConfig,
    pub connections: usize,
}

/// Interleaves posters between accounts in proportion to their connections
/// (`[A:3, B:2]` → `A B A B A`), so a small file that needs few posters
/// still spreads over every account.
fn poster_accounts(accounts: &[PostAccount]) -> Vec<usize> {
    let mut left: Vec<usize> = accounts.iter().map(|a| a.connections).collect();
    let mut out = Vec::with_capacity(left.iter().sum());
    while left.iter().any(|&n| n > 0) {
        for (i, n) in left.iter_mut().enumerate() {
            if *n > 0 {
                *n -= 1;
                out.push(i);
            }
        }
    }
    out
}

struct SegJob {
    idx: u64,
    offset: u64,
    data: Bytes,
    crc32: u32,
    message_id: String,
    needs_stat: bool,
    file_crc32: Option<u32>,
    snapshot: (Sha256State, u32),
    _permit: OwnedSemaphorePermit,
}

enum Event {
    Confirmed {
        idx: u64,
        len: u64,
        /// Encoded article size to persist in `segments` (`None` when the
        /// segment was already confirmed in SQLite from an earlier run).
        article_bytes: Option<u64>,
        snapshot: (Sha256State, u32),
        posted: bool,
    },
    Fatal(TransferError),
}

struct Ctx {
    cfg: EngineConfig,
    /// Upload accounts; poster `i` uses `accounts[poster_accounts[i]]`.
    accounts: Vec<NntpConfig>,
    /// Max pooled idle connections allowed per upload account.
    account_limits: Vec<usize>,
    poster_accounts: Vec<usize>,
    pool: Arc<NntpPool>,
    conn_gate: Option<Arc<Semaphore>>,
    store: CheckpointStore,
    limits: Arc<Limits>,
    control: TransferControl,
    stop: CancellationToken,
    progress: Arc<Progress>,
    file_id: String,
    original_name: String,
    publish_name: String,
    /// Random `From:`, Message-ID domain and private obfuscation seed of this job.
    identity: PosterIdentity,
    /// Newsgroups used for this file (single picked group when rotating in strong mode).
    groups: Vec<String>,
    file_index: usize,
    file_count: usize,
    size: u64,
    total: u64,
    /// `true` for in-memory PAR2 volumes (never charges download limits).
    is_in_memory: bool,
    /// Optional parent progress slot receiving `bytes_uploaded` for traffic/quota accounting.
    upload_sink: Option<Arc<Progress>>,
}

impl Ctx {
    fn seg_len(&self, idx: u64) -> u64 {
        let start = idx * self.cfg.segment_size;
        self.size.saturating_sub(start).min(self.cfg.segment_size)
    }

    async fn backoff(&self, attempt: u32) {
        let base = self.cfg.backoff_base.as_millis() as u64;
        let exp = base
            .saturating_mul(1u64 << attempt.min(16))
            .min(self.cfg.backoff_max.as_millis() as u64);
        let jitter = u16::from_le_bytes(reborn_core::ids::random_bytes::<2>()) as u64 % base.max(1);
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_millis(exp + jitter)) => {}
            _ = self.stop.cancelled() => {}
        }
    }

    /// Cancel-aware sleep, never longer than `backoff_max`.
    async fn pause(&self, d: Duration) {
        tokio::select! {
            _ = tokio::time::sleep(d.min(self.cfg.backoff_max)) => {}
            _ = self.stop.cancelled() => {}
        }
    }
}

/// Aborts the spawned tasks when dropped (cancellation safety).
struct AbortOnDrop(Vec<tokio::task::AbortHandle>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        for h in &self.0 {
            h.abort();
        }
    }
}

pub fn total_segments(size: u64, segment_size: u64) -> u64 {
    size.div_ceil(segment_size).max(1)
}

impl Engine {
    pub fn new(
        cfg: EngineConfig,
        nntp: NntpConfig,
        store: CheckpointStore,
        limits: Arc<Limits>,
    ) -> Result<Self, TransferError> {
        let connections = cfg.nntp_connections;
        Self::with_accounts(cfg, vec![PostAccount { nntp, connections }], store, limits)
    }

    /// Posts through several accounts at once: `cfg.nntp_connections` becomes
    /// the sum of their connections. A [`ConnectionSplit`] (download and
    /// upload sharing one account) needs exactly one account.
    pub fn with_accounts(
        mut cfg: EngineConfig,
        accounts: Vec<PostAccount>,
        store: CheckpointStore,
        limits: Arc<Limits>,
    ) -> Result<Self, TransferError> {
        let Some(first) = accounts.first() else {
            return Err(TransferError::Config(
                "at least one upload account is required".into(),
            ));
        };
        if accounts.iter().any(|a| a.connections == 0) {
            return Err(TransferError::Config(
                "every upload account needs a connection".into(),
            ));
        }
        if cfg.split.is_some() && accounts.len() != 1 {
            return Err(TransferError::Config(
                "a connection split needs exactly one upload account".into(),
            ));
        }
        cfg.nntp_connections = accounts.iter().map(|a| a.connections).sum();
        cfg.validate()?;
        Ok(Self {
            cfg,
            nntp: first.nntp.clone(),
            accounts,
            store,
            limits,
            pool: Arc::new(NntpPool::new()),
            shared_pool: false,
            conn_gate: None,
        })
    }

    /// Reuses an externally managed [`NntpPool`] so connections stay warm
    /// across jobs in a long-running worker.
    pub fn with_pool(mut self, pool: Arc<NntpPool>) -> Self {
        self.pool = pool;
        self.shared_pool = true;
        self
    }

    /// Bounds concurrent posting for jobs using the same account and pool.
    /// Jobs with a connection split use the split's own connection tokens.
    pub fn with_connection_gate(mut self, gate: Arc<Semaphore>) -> Self {
        self.conn_gate = Some(gate);
        self
    }

    /// `true` when the caller attached a persistent pool shared across jobs.
    pub fn has_shared_pool(&self) -> bool {
        self.shared_pool
    }

    /// Transfers (or resumes) one file. Idempotent: a completed file returns
    /// its stored result without touching the network.
    pub async fn transfer_file(
        &self,
        input: FileInput,
        control: &TransferControl,
        progress: Arc<Progress>,
    ) -> Result<FileOutcome, TransferError> {
        self.transfer_file_with_prefetch(input, control, progress, None)
            .await
    }

    /// Like [`Engine::transfer_file`], firing `on_prefetch` once the reader
    /// reaches the prefetch threshold (immediately for small files, or at ~85%
    /// for larger ones) so the worker can prepare the next job well before the
    /// PAR2 tail starts.
    pub(crate) async fn transfer_file_with_prefetch(
        &self,
        input: FileInput,
        control: &TransferControl,
        progress: Arc<Progress>,
        on_prefetch: Option<crate::job::OnFinalize>,
    ) -> Result<FileOutcome, TransferError> {
        self.transfer_file_with_hooks(input, control, progress, on_prefetch, None)
            .await
    }

    /// Fires `on_read_done` after the source has been consumed and all
    /// segments have been queued, before waiting for posting or PAR2.
    pub async fn transfer_file_with_hooks(
        &self,
        input: FileInput,
        control: &TransferControl,
        progress: Arc<Progress>,
        on_prefetch: Option<crate::job::OnFinalize>,
        on_read_done: Option<crate::job::OnFinalize>,
    ) -> Result<FileOutcome, TransferError> {
        self.transfer_file_inner(
            input,
            FileMode {
                on_prefetch,
                on_read_done,
                ..FileMode::DATA
            },
            control,
            progress,
        )
        .await
    }

    /// Posts an in-memory PAR 2.0 volume (`<base>.par2` or `<base>.volX+Y.par2`)
    /// through the same NNTP pool and obfuscation policy without touching disk,
    /// without charging the download limiter, and forwarding uploaded bytes to
    /// `upload_sink`.
    pub async fn transfer_par2_volume(
        &self,
        vol_file_id: String,
        job_id: &str,
        vol: Par2Volume,
        control: &TransferControl,
        upload_sink: Arc<Progress>,
    ) -> Result<NzbFile, TransferError> {
        let size = vol.len();
        let name = vol.file_name;
        let input = FileInput {
            file_id: vol_file_id,
            job_id: job_id.to_string(),
            file_index: 0,
            file_count: 1,
            original_name: name.clone(),
            path: vec![],
            size,
            source: Arc::new(MemByteSource(vol.chunks)),
        };
        let par2_progress = Arc::new(Progress::default());
        let outcome = self
            .transfer_file_inner(
                input,
                FileMode {
                    publish_name: Some(name),
                    allow_par2: false,
                    upload_sink: Some(upload_sink),
                    on_prefetch: None,
                    on_read_done: None,
                },
                control,
                par2_progress,
            )
            .await?;
        Ok(outcome.nzb_file)
    }

    /// Rebuilds completed PAR 2.0 volume `NzbFile` entries from SQLite without
    /// touching the network (used when retrying or resuming a job whose earlier
    /// files and PAR2 sets already completed).
    pub async fn rebuild_par2_nzb_files(
        &self,
        job_id: &str,
        volume_file_ids: &[String],
    ) -> Result<Vec<NzbFile>, TransferError> {
        let job = job_id.to_string();
        let fresh = PosterIdentity::random();
        let identity = self
            .store
            .run(move |s| s.job_identity(&job, &fresh))
            .await?;
        let mut out = Vec::with_capacity(volume_file_ids.len());
        for vid in volume_file_ids {
            let id = vid.clone();
            let Some(rec) = self.store.run(move |s| s.file(&id)).await? else {
                return Err(TransferError::Internal(format!(
                    "missing PAR2 volume record {vid}"
                )));
            };
            if rec.status != FileStatus::Complete {
                return Err(TransferError::Internal(format!(
                    "PAR2 volume {vid} is not complete"
                )));
            }
            let id = vid.clone();
            let segs = self.store.run(move |s| s.segments(&id)).await?;
            let groups = if self.cfg.obfuscation.is_per_article() && self.cfg.newsgroups.len() > 1 {
                identity
                    .obfuscation_seed
                    .pick_group(&rec.file_id, &self.cfg.newsgroups)
                    .map(|g| vec![g.to_string()])
                    .unwrap_or_else(|| self.cfg.newsgroups.clone())
            } else {
                self.cfg.newsgroups.clone()
            };
            out.push(NzbFile {
                poster: identity.poster.clone(),
                date: reborn_core::now_unix(),
                subject: naming::subject(&rec.publish_name, 0, 1, 1, rec.total_segments as u32),
                groups,
                segments: segs
                    .iter()
                    .map(|s| Segment {
                        number: s.idx as u32 + 1,
                        bytes: s.article_bytes.unwrap_or(s.len),
                        message_id: s.message_id.clone(),
                    })
                    .collect(),
            });
        }
        Ok(out)
    }

    /// Deterministically regenerates the PAR 2.0 volumes for an already-complete
    /// parent file by re-streaming `source` from byte 0 (applying the same
    /// container sanitizer if enabled) and verifying SHA-256 against
    /// `record.sha256`. Used to recover cleanly if a previous attempt was
    /// interrupted before all PAR2 volumes finished posting.
    pub async fn regenerate_par2_volumes(
        &self,
        record: &FileRecord,
        file_count: usize,
        par2_cfg: Par2Config,
        source: Arc<dyn ByteSource>,
        control: &TransferControl,
    ) -> Result<Vec<Par2Volume>, TransferError> {
        let Some(expected_sha) = record.sha256.as_deref() else {
            return Err(TransferError::Internal(format!(
                "missing sha256 for completed file {}",
                record.file_id
            )));
        };
        let Some(mut enc) = StreamingPar2::new(
            record.publish_name.clone(),
            file_count,
            record.size,
            record.segment_size,
            par2_cfg,
        ) else {
            return Ok(Vec::new());
        };
        let identity = {
            let job = record.job_id.clone();
            let fresh = PosterIdentity::random();
            self.store
                .run(move |s| s.job_identity(&job, &fresh))
                .await?
        };
        let stop = control.token().child_token();
        let open_at = |offset: u64| {
            let source = Arc::clone(&source);
            let stop = stop.clone();
            let cfg = self.cfg.clone();
            async move {
                let mut attempt = 0u32;
                loop {
                    let r = tokio::select! {
                        r = source.open(offset) => r,
                        _ = stop.cancelled() => return Err(TransferError::Cancelled),
                    };
                    match r {
                        Ok(o) => return Ok(o),
                        Err(e) if e.is_transient() && attempt < cfg.max_source_reopens => {
                            if let SourceError::RateLimited {
                                retry_after_secs: Some(s),
                            } = &e
                            {
                                tokio::select! {
                                    _ = tokio::time::sleep(Duration::from_secs(*s)) => {}
                                    _ = stop.cancelled() => return Err(TransferError::Cancelled),
                                }
                            } else {
                                let base = cfg.backoff_base.as_millis() as u64;
                                let exp = base
                                    .saturating_mul(1u64 << attempt.min(16))
                                    .min(cfg.backoff_max.as_millis() as u64);
                                tokio::select! {
                                    _ = tokio::time::sleep(Duration::from_millis(exp)) => {}
                                    _ = stop.cancelled() => return Err(TransferError::Cancelled),
                                }
                            }
                            attempt += 1;
                        }
                        Err(e) => return Err(e.into()),
                    }
                }
            }
        };

        let mut opened = open_at(0).await?;
        if opened.start_offset != 0 {
            return Err(TransferError::SourceChanged(
                "server returned an unexpected range during PAR2 recovery".into(),
            ));
        }
        if let Some(size) = opened.validators.size
            && size != record.size
        {
            return Err(TransferError::SourceChanged(format!(
                "size is {size}, expected {}",
                record.size
            )));
        }
        if let Some(v) = &record.validators
            && !v.compatible_with(&opened.validators)
        {
            return Err(TransferError::SourceChanged(
                "ETag/Last-Modified changed before PAR2 recovery completed".into(),
            ));
        }

        let mut sanitizer = self
            .cfg
            .obfuscation
            .should_sanitize_media()
            .then(|| MediaSanitizer::new(identity.obfuscation_seed.media_uid(&record.file_id)));
        let (tx, mut rx) = mpsc::channel::<Bytes>(2);
        let stop_par2 = stop.clone();
        let handle = tokio::task::spawn_blocking(move || {
            while let Some(chunk) = rx.blocking_recv() {
                if stop_par2.is_cancelled() {
                    return Ok(Vec::new());
                }
                enc.push_bytes(chunk);
            }
            if stop_par2.is_cancelled() {
                return Ok(Vec::new());
            }
            enc.finish()
        });

        let mut sha = ResumableSha256::new();
        let mut raw_pos = 0u64;
        let mut pos = 0u64;
        let mut reopens = 0u32;
        loop {
            if control.is_paused() {
                tokio::select! {
                    _ = control.wait_while_paused() => {}
                    _ = stop.cancelled() => return Err(TransferError::Cancelled),
                }
            }
            if stop.is_cancelled() {
                return Err(TransferError::Cancelled);
            }
            let next = tokio::select! {
                n = opened.stream.next() => n,
                _ = stop.cancelled() => return Err(TransferError::Cancelled),
            };
            match next {
                Some(Ok(b)) => {
                    if b.is_empty() {
                        continue;
                    }
                    self.limits.download.acquire(b.len() as u64).await;
                    raw_pos += b.len() as u64;
                    let chunk = if let Some(san) = &mut sanitizer {
                        if san.try_advance_passthrough(b.len()) {
                            b
                        } else {
                            let mut out = Vec::with_capacity(b.len());
                            san.push(&b, &mut out);
                            Bytes::from(out)
                        }
                    } else {
                        b
                    };
                    if !chunk.is_empty() {
                        pos += chunk.len() as u64;
                        if pos > record.size {
                            return Err(TransferError::SourceChanged(
                                "source is larger than announced".into(),
                            ));
                        }
                        sha.update(&chunk);
                        let sent = tokio::select! {
                            r = tx.send(chunk) => r.is_ok(),
                            _ = stop.cancelled() => return Err(TransferError::Cancelled),
                        };
                        if !sent {
                            break;
                        }
                    }
                }
                None => {
                    if raw_pos >= record.size
                        && let Some(san) = &mut sanitizer
                    {
                        let mut tail = Vec::new();
                        san.finish(&mut tail);
                        if !tail.is_empty() {
                            let chunk = Bytes::from(tail);
                            pos += chunk.len() as u64;
                            if pos > record.size {
                                return Err(TransferError::SourceChanged(
                                    "source is larger than announced".into(),
                                ));
                            }
                            sha.update(&chunk);
                            let _ = tokio::select! {
                                r = tx.send(chunk) => r,
                                _ = stop.cancelled() => return Err(TransferError::Cancelled),
                            };
                        }
                    }
                    if pos == record.size {
                        break;
                    }
                    reopens += 1;
                    if reopens > self.cfg.max_source_reopens {
                        return Err(TransferError::Truncated {
                            expected: record.size,
                            got: pos,
                        });
                    }
                    let o = open_at(raw_pos).await?;
                    if o.start_offset != raw_pos {
                        return Err(TransferError::Truncated {
                            expected: record.size,
                            got: pos,
                        });
                    }
                    opened = o;
                }
                Some(Err(e)) => {
                    if e.is_permanent() || e.is_account_problem() {
                        return Err(TransferError::Source(e));
                    }
                    reopens += 1;
                    if reopens > self.cfg.max_source_reopens {
                        return Err(TransferError::Source(e));
                    }
                    let o = open_at(raw_pos).await?;
                    if o.start_offset != raw_pos {
                        return Err(TransferError::Truncated {
                            expected: record.size,
                            got: pos,
                        });
                    }
                    opened = o;
                }
            }
        }
        drop(tx);
        if pos != record.size {
            return Err(TransferError::Truncated {
                expected: record.size,
                got: pos,
            });
        }
        let actual_sha = sha.finalize_hex();
        if actual_sha != expected_sha {
            return Err(TransferError::SourceChanged(
                "source content changed before PAR2 recovery completed".into(),
            ));
        }
        handle
            .await
            .map_err(|e| TransferError::Internal(format!("PAR2 worker failed: {e}")))?
            .map_err(|e| TransferError::Internal(format!("PAR2 finalization failed: {e}")))
    }

    async fn transfer_file_inner(
        &self,
        input: FileInput,
        mode: FileMode,
        control: &TransferControl,
        progress: Arc<Progress>,
    ) -> Result<FileOutcome, TransferError> {
        let FileMode {
            publish_name: publish_name_override,
            allow_par2,
            upload_sink,
            on_prefetch,
            on_read_done,
        } = mode;
        // Acquiring the job's identity refreshes retention before loading
        // any checkpoint rows that the transfer will use.
        let identity = {
            let job = input.job_id.clone();
            let fresh = PosterIdentity::random();
            self.store
                .run(move |s| s.job_identity(&job, &fresh))
                .await?
        };
        let total = total_segments(input.size, self.cfg.segment_size);
        let candidate = FileRecord {
            file_id: input.file_id.clone(),
            job_id: input.job_id.clone(),
            file_index: input.file_index,
            original_name: input.original_name.clone(),
            original_path: input.path.clone(),
            publish_name: String::new(), // chosen below
            size: input.size,
            segment_size: self.cfg.segment_size,
            total_segments: total,
            validators: None,
            confirmed_contiguous: 0,
            sha_state: None,
            crc_state: None,
            sha256: None,
            sample_hash: None,
            status: FileStatus::InProgress,
            resets: 0,
            media_info: None,
        };
        // One random id per job, persisted through the first
        // file record of the job (reused on retries and resumes).
        let mut candidate = candidate;
        candidate.publish_name = match publish_name_override {
            Some(exact) => exact,
            None => {
                let job_random_id = {
                    let job = input.job_id.clone();
                    let existing = self.store.run(move |s| s.files_of_job(&job)).await?;
                    existing
                        .iter()
                        .find_map(|f| {
                            let p = f.publish_name.split(['.', '-']).next().unwrap_or("");
                            (p.len() == 26).then(|| p.to_string())
                        })
                        .unwrap_or_else(reborn_core::ids::random_name_id)
                };
                naming::choose_publish_name(
                    &input.original_name,
                    &job_random_id,
                    input.file_index,
                    input.file_count,
                )
            }
        };
        let rec = self
            .store
            .run(move |s| s.get_or_create_file(&candidate))
            .await?;
        progress.total_bytes.store(rec.size, Ordering::Relaxed);
        progress.total_segments.store(total, Ordering::Relaxed);

        let groups = if self.cfg.obfuscation.is_per_article() && self.cfg.newsgroups.len() > 1 {
            identity
                .obfuscation_seed
                .pick_group(&rec.file_id, &self.cfg.newsgroups)
                .map(|g| vec![g.to_string()])
                .unwrap_or_else(|| self.cfg.newsgroups.clone())
        } else {
            self.cfg.newsgroups.clone()
        };

        let mut cfg = self.cfg.clone();
        // Never generate PAR2 for PAR2 volumes or inputs that are already `.par2`.
        if !allow_par2
            || reborn_par2::is_par2_name(&input.original_name)
            || reborn_par2::is_par2_name(&rec.publish_name)
        {
            cfg.par2 = Par2Config::disabled();
        }
        if !allow_par2 {
            cfg.obfuscation.sanitize_media = false;
            // In-memory PAR2 volumes do not compete with an active NNTP download.
            cfg.split = None;
        }

        let ctx = Arc::new(Ctx {
            cfg,
            accounts: self.accounts.iter().map(|a| a.nntp.clone()).collect(),
            account_limits: self.accounts.iter().map(|a| a.connections).collect(),
            poster_accounts: poster_accounts(&self.accounts),
            pool: Arc::clone(&self.pool),
            conn_gate: if self.cfg.split.is_none() {
                self.conn_gate.clone()
            } else {
                None
            },
            store: self.store.clone(),
            limits: Arc::clone(&self.limits),
            control: control.clone(),
            stop: control.token().child_token(),
            progress: Arc::clone(&progress),
            file_id: rec.file_id.clone(),
            original_name: rec.original_name.clone(),
            publish_name: rec.publish_name.clone(),
            identity,
            groups,
            file_index: input.file_index,
            file_count: input.file_count,
            size: rec.size,
            total,
            is_in_memory: !allow_par2,
            upload_sink,
        });

        if rec.status == FileStatus::Complete {
            let segs = self.store.run({
                let id = rec.file_id.clone();
                move |s| s.segments(&id)
            });
            let segs = segs.await?;
            progress
                .segments_skipped
                .store(segs.len() as u64, Ordering::Relaxed);
            progress
                .segments_confirmed
                .store(segs.len() as u64, Ordering::Relaxed);
            progress.bytes_confirmed.store(rec.size, Ordering::Relaxed);
            let nzb_file = build_nzb_file(&ctx, &segs);
            let media_info = rec
                .media_info
                .as_deref()
                .and_then(|j| serde_json::from_str::<MediaProbeInfo>(j).ok());
            return Ok(FileOutcome {
                record: rec,
                nzb_file,
                posted: 0,
                skipped: segs.len() as u64,
                par2_volumes: Vec::new(),
                par2_skipped: false,
                par2_capped: false,
                media_info,
            });
        }

        // Progress starts at the checkpoint.
        let k = rec.confirmed_contiguous.min(total);
        progress.segments_confirmed.store(k, Ordering::Relaxed);
        progress
            .bytes_confirmed
            .store((k * self.cfg.segment_size).min(rec.size), Ordering::Relaxed);

        let budget = Arc::new(Semaphore::new((self.cfg.buffer_budget / 1024) as usize));
        let queue_depth = self.cfg.nntp_connections * 2;
        let (job_tx, job_rx) = mpsc::channel::<SegJob>(queue_depth);
        let job_rx = Arc::new(AsyncMutex::new(job_rx));
        let (ev_tx, mut ev_rx) = mpsc::unbounded_channel::<Event>();

        if ctx.cfg.split.is_some() {
            // Release all idle pooled connections BEFORE spawning `read_loop`
            // so an NZB download sharing the same account never competes with
            // parked upload sockets (even if profiles differ in port/TLS).
            self.pool.close_all().await;
        } else {
            // Trim excess idle connections if an account's connection budget
            // shrank (e.g. multi-account split or config change).
            for a in &self.accounts {
                self.pool.trim(&a.nntp, a.connections).await;
            }
        }

        let reader = {
            let ctx = Arc::clone(&ctx);
            let ev_tx = ev_tx.clone();
            let rec = rec.clone();
            let source = Arc::clone(&input.source);
            let on_prefetch = on_prefetch.clone();
            tokio::spawn(async move {
                let r = read_loop(
                    &ctx,
                    source,
                    rec,
                    job_tx,
                    queue_depth,
                    ev_tx.clone(),
                    budget,
                    on_prefetch,
                    on_read_done,
                )
                .await;
                if let Err(e) = &r
                    && !matches!(e, TransferError::Cancelled)
                {
                    ctx.stop.cancel();
                }
                r
            })
        };

        let poster_count = ctx.cfg.nntp_connections.min(total as usize).max(1);
        let posters: Vec<_> = (0..poster_count)
            .map(|i| {
                let ctx = Arc::clone(&ctx);
                let rx = Arc::clone(&job_rx);
                let ev_tx = ev_tx.clone();
                // Staggered start applies only when opening cold connections;
                // warm connections from `ctx.pool` start immediately.
                let stagger = POSTER_STAGGER * i as u32;
                tokio::spawn(async move {
                    let account = ctx.poster_accounts.get(i).copied().unwrap_or(0);
                    if let Err(e) = post_loop(&ctx, account, stagger, rx, ev_tx.clone()).await {
                        let _ = ev_tx.send(Event::Fatal(e));
                        ctx.stop.cancel();
                    }
                })
            })
            .collect();
        drop(ev_tx);
        let controller = ctx
            .cfg
            .split
            .as_ref()
            .filter(|s| s.is_adaptive())
            .map(|split| {
                let split = Arc::clone(split);
                let progress = Arc::clone(&progress);
                let control = control.clone();
                tokio::spawn(async move {
                    split
                        .control(
                            || progress.bytes_confirmed.load(Ordering::Relaxed),
                            || control.is_paused(),
                        )
                        .await
                })
            });

        // If this future is dropped, no task may keep posting.
        let _guard = AbortOnDrop(
            std::iter::once(reader.abort_handle())
                .chain(posters.iter().map(|p| p.abort_handle()))
                .chain(controller.iter().map(|c| c.abort_handle()))
                .collect(),
        );

        // Collector: batch segment confirmations and advance the contiguous
        // checkpoint off the NNTP posting hot path.
        const CONFIRM_BATCH_MAX: usize = 64;
        const CONFIRM_FLUSH_INTERVAL: Duration = Duration::from_millis(500);
        let mut contiguous = rec.confirmed_contiguous;
        let mut pending: BTreeMap<u64, (Sha256State, u32)> = BTreeMap::new();
        let mut pending_confirms: Vec<(u64, u64)> = Vec::with_capacity(CONFIRM_BATCH_MAX);
        let mut pending_checkpoint: Option<(u64, Sha256State, u32)> = None;
        let mut last_flush = Instant::now();
        let mut first_error: Option<TransferError> = None;
        // Once any SQLite flush fails, never advance the checkpoint in a later
        // flush — otherwise `confirmed_contiguous` could leapfrog segments
        // whose `confirm` was lost in the failed batch.
        let mut store_failed = false;
        let mut posted = 0u64;

        let handle_event = |ev: Event,
                            posted: &mut u64,
                            contiguous: &mut u64,
                            pending: &mut BTreeMap<u64, (Sha256State, u32)>,
                            pending_confirms: &mut Vec<(u64, u64)>,
                            pending_checkpoint: &mut Option<(u64, Sha256State, u32)>,
                            first_error: &mut Option<TransferError>| {
            match ev {
                Event::Confirmed {
                    idx,
                    len,
                    article_bytes,
                    snapshot,
                    posted: p,
                } => {
                    if p {
                        *posted += 1;
                    } else {
                        progress.segments_skipped.fetch_add(1, Ordering::Relaxed);
                    }
                    if let Some(bytes) = article_bytes {
                        pending_confirms.push((idx, bytes));
                    }
                    progress.segments_confirmed.fetch_add(1, Ordering::Relaxed);
                    progress.bytes_confirmed.fetch_add(len, Ordering::Relaxed);
                    if idx >= *contiguous {
                        pending.insert(idx, snapshot);
                    }
                    let mut last = None;
                    while let Some(s) = pending.remove(contiguous) {
                        *contiguous += 1;
                        last = Some(s);
                    }
                    if let Some((sha, crc)) = last {
                        *pending_checkpoint = Some((*contiguous, sha, crc));
                    }
                }
                Event::Fatal(e) => {
                    if first_error.is_none() {
                        *first_error = Some(e);
                    }
                }
            }
        };

        loop {
            let has_pending = !pending_confirms.is_empty() || pending_checkpoint.is_some();
            let ev_opt = if has_pending && !store_failed {
                let deadline = tokio::time::Instant::from_std(last_flush + CONFIRM_FLUSH_INTERVAL);
                tokio::select! {
                    ev = ev_rx.recv() => Some(ev),
                    _ = tokio::time::sleep_until(deadline) => None,
                }
            } else {
                Some(ev_rx.recv().await)
            };

            let mut channel_closed = false;
            if let Some(received) = ev_opt {
                match received {
                    Some(ev) => {
                        handle_event(
                            ev,
                            &mut posted,
                            &mut contiguous,
                            &mut pending,
                            &mut pending_confirms,
                            &mut pending_checkpoint,
                            &mut first_error,
                        );
                        // Coalesce any other already-queued confirmations into this batch.
                        while pending_confirms.len() < CONFIRM_BATCH_MAX {
                            match ev_rx.try_recv() {
                                Ok(ev2) => handle_event(
                                    ev2,
                                    &mut posted,
                                    &mut contiguous,
                                    &mut pending,
                                    &mut pending_confirms,
                                    &mut pending_checkpoint,
                                    &mut first_error,
                                ),
                                Err(_) => break,
                            }
                        }
                    }
                    None => channel_closed = true,
                }
            }

            let should_flush = !store_failed
                && (!pending_confirms.is_empty() || pending_checkpoint.is_some())
                && (channel_closed
                    || pending_confirms.len() >= CONFIRM_BATCH_MAX
                    || last_flush.elapsed() >= CONFIRM_FLUSH_INTERVAL);
            if should_flush {
                let id = ctx.file_id.clone();
                let batch = std::mem::take(&mut pending_confirms);
                let cp = pending_checkpoint.take();
                if let Err(e) = self
                    .store
                    .run(move |s| {
                        let cp_ref = cp.as_ref().map(|(c, sha, crc)| (*c, sha, *crc));
                        s.confirm_and_advance_batch(&id, &batch, cp_ref)
                    })
                    .await
                {
                    store_failed = true;
                    ctx.stop.cancel();
                    if first_error.is_none() {
                        first_error = Some(e.into());
                    }
                }
                last_flush = Instant::now();
            }
            if channel_closed {
                break;
            }
        }

        let reader_result = reader
            .await
            .map_err(|e| TransferError::Internal(e.to_string()))?;
        for p in posters {
            let _ = p.await;
        }
        if let Some(e) = first_error {
            return Err(e);
        }
        let (sha256, sample_hash, par2_volumes, par2_skipped, par2_capped, media_info) =
            match reader_result {
                Ok(v) => v,
                Err(e) => return Err(e),
            };
        if control.is_cancelled() {
            return Err(TransferError::Cancelled);
        }
        if contiguous != total {
            return Err(TransferError::Internal(format!(
                "only {contiguous}/{total} segments confirmed"
            )));
        }
        let par2_record = if allow_par2 {
            if !par2_volumes.is_empty() {
                let vol_ids: Vec<String> = par2_volumes
                    .iter()
                    .map(|v| format!("{}:r{}:par2:{}", ctx.file_id, rec.resets, v.file_name))
                    .collect();
                Some((
                    rec.resets,
                    Par2SetRecord {
                        volume_file_ids: vol_ids,
                        state: Par2SetState::InProgress,
                        capped: par2_capped,
                        redundancy_percent: ctx.cfg.par2.redundancy_percent,
                        max_ram_bytes: ctx.cfg.par2.effective_max_ram_bytes(),
                    },
                ))
            } else if par2_skipped {
                Some((
                    rec.resets,
                    Par2SetRecord {
                        volume_file_ids: Vec::new(),
                        state: Par2SetState::Skipped,
                        capped: par2_capped,
                        redundancy_percent: ctx.cfg.par2.redundancy_percent,
                        max_ram_bytes: ctx.cfg.par2.effective_max_ram_bytes(),
                    },
                ))
            } else if par2_capped {
                Some((
                    rec.resets,
                    Par2SetRecord {
                        volume_file_ids: Vec::new(),
                        state: Par2SetState::CappedOmitted,
                        capped: true,
                        redundancy_percent: ctx.cfg.par2.redundancy_percent,
                        max_ram_bytes: ctx.cfg.par2.effective_max_ram_bytes(),
                    },
                ))
            } else {
                None
            }
        } else {
            None
        };
        let media_info_json = media_info
            .as_ref()
            .and_then(|m| serde_json::to_string(m).ok());
        let id = ctx.file_id.clone();
        let sha = sha256.clone();
        let sample = sample_hash.clone();
        let segs = self
            .store
            .run(move |s| {
                s.complete_file_full(
                    &id,
                    &sha,
                    sample.as_deref(),
                    par2_record.as_ref().map(|(r, p)| (*r, p)),
                    media_info_json.as_deref(),
                )?;
                s.segments(&id)
            })
            .await?;
        let record = {
            let id = ctx.file_id.clone();
            self.store
                .run(move |s| s.file(&id))
                .await?
                .ok_or_else(|| TransferError::Internal("record vanished".into()))?
        };
        let nzb_file = build_nzb_file(&ctx, &segs);
        Ok(FileOutcome {
            record,
            nzb_file,
            posted,
            skipped: total - posted,
            par2_volumes,
            par2_skipped,
            par2_capped,
            media_info,
        })
    }
}

fn build_nzb_file(ctx: &Ctx, segs: &[SegmentRecord]) -> NzbFile {
    NzbFile {
        poster: ctx.identity.poster.clone(),
        date: reborn_core::now_unix(),
        subject: naming::subject(
            &ctx.publish_name,
            ctx.file_index,
            ctx.file_count,
            1,
            ctx.total as u32,
        ),
        groups: ctx.groups.clone(),
        segments: segs
            .iter()
            .map(|s| Segment {
                number: s.idx as u32 + 1,
                bytes: s.article_bytes.unwrap_or(s.len),
                message_id: s.message_id.clone(),
            })
            .collect(),
    }
}

/// Opens the source with retries for transient errors.
async fn open_source(
    ctx: &Ctx,
    source: &Arc<dyn ByteSource>,
    offset: u64,
) -> Result<reborn_providers::OpenedStream, TransferError> {
    let mut attempt = 0;
    loop {
        let r = tokio::select! {
            r = source.open(offset) => r,
            _ = ctx.stop.cancelled() => return Err(TransferError::Cancelled),
        };
        match r {
            Ok(o) => return Ok(o),
            Err(e) if e.is_transient() && attempt < ctx.cfg.max_source_reopens => {
                if let SourceError::RateLimited {
                    retry_after_secs: Some(s),
                } = &e
                {
                    tokio::select! {
                        _ = tokio::time::sleep(Duration::from_secs(*s)) => {}
                        _ = ctx.stop.cancelled() => return Err(TransferError::Cancelled),
                    }
                } else {
                    ctx.backoff(attempt).await;
                }
                attempt += 1;
            }
            Err(e) => return Err(e.into()),
        }
    }
}

fn is_sanitizable_media_file(name: &str, media_info: Option<&MediaProbeInfo>) -> bool {
    if media_info
        .is_some_and(|m| matches!(m.container_ext.as_str(), "mkv" | "webm" | "mp4" | "mov"))
    {
        return true;
    }
    name.rsplit_once('.').is_some_and(|(_, ext)| {
        ext.eq_ignore_ascii_case("mkv")
            || ext.eq_ignore_ascii_case("webm")
            || ext.eq_ignore_ascii_case("mka")
            || ext.eq_ignore_ascii_case("mks")
            || ext.eq_ignore_ascii_case("mk3d")
            || ext.eq_ignore_ascii_case("mp4")
            || ext.eq_ignore_ascii_case("m4v")
            || ext.eq_ignore_ascii_case("m4a")
            || ext.eq_ignore_ascii_case("mov")
    })
}

/// Maximum segments planned in one SQLite transaction when `job_tx` already
/// has buffered work for posters (cuts WAL write amplification ~16x without
/// stalling cold starts or slow downloads).
const PLAN_BATCH_MAX: usize = 16;

/// Files at or below this size trigger next-job prefetch immediately on the
/// first segment so short files never stall waiting for AllDebrid resolution.
const EARLY_PREFETCH_SMALL_FILE_BYTES: u64 = 300 * 1024 * 1024;

async fn flush_planned(
    ctx: &Ctx,
    pending: &mut Vec<(SegJob, SegmentRecord)>,
    job_tx: &mpsc::Sender<SegJob>,
) -> Result<(), TransferError> {
    if pending.is_empty() {
        return Ok(());
    }
    let batch: Vec<(SegJob, SegmentRecord)> = std::mem::take(pending);
    let segs: Vec<SegmentRecord> = batch.iter().map(|(_, s)| s.clone()).collect();
    let id = ctx.file_id.clone();
    let planned = ctx
        .store
        .run(move |s| s.plan_segments_batch(&id, &segs))
        .await?;
    for ((mut job, _), rec) in batch.into_iter().zip(planned) {
        job.message_id = rec.message_id;
        let waited = std::time::Instant::now();
        // Posters stop on cancel without closing the queue: a full queue
        // would block this send forever (e.g. with a throttled upload).
        let sent = tokio::select! {
            r = job_tx.send(job) => r.is_ok(),
            _ = ctx.stop.cancelled() => false,
        };
        if !sent {
            return Err(TransferError::Cancelled);
        }
        if let Some(split) = &ctx.cfg.split {
            split.record_blocked(waited.elapsed());
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments, clippy::type_complexity)]
async fn read_loop(
    ctx: &Ctx,
    source: Arc<dyn ByteSource>,
    rec: FileRecord,
    job_tx: mpsc::Sender<SegJob>,
    queue_depth: usize,
    ev_tx: mpsc::UnboundedSender<Event>,
    budget: Arc<Semaphore>,
    mut on_prefetch: Option<crate::job::OnFinalize>,
    on_read_done: Option<crate::job::OnFinalize>,
) -> Result<
    (
        String,
        Option<String>,
        Vec<Par2Volume>,
        bool,
        bool,
        Option<MediaProbeInfo>,
    ),
    TransferError,
> {
    let seg_size = ctx.cfg.segment_size;
    let k = rec.confirmed_contiguous.min(ctx.total);
    let k_bytes = (k * seg_size).min(ctx.size);
    // Preserve already-persisted streaming probe metadata across resumes.
    let mut persisted_media_info: Option<reborn_media::MediaProbeInfo> = rec
        .media_info
        .as_deref()
        .and_then(|j| serde_json::from_str(j).ok());

    // MediaSanitizer is a stateful container parser (MKV/WebM and MP4/MOV):
    // resuming mid-file would leave trailing Tags or trailing moov metadata
    // unsanitized and fail CRC checks if metadata straddled the resume
    // boundary. Re-read sanitizable containers from byte 0 so confirmed
    // segments are verified and skipped without re-uploading.
    let must_read_from_start = k > 0
        && ctx.cfg.obfuscation.should_sanitize_media()
        && is_sanitizable_media_file(&ctx.original_name, persisted_media_info.as_ref());

    // Restore hash state at boundary k, if any.
    let restored = if must_read_from_start {
        None
    } else {
        match (&rec.sha_state, rec.crc_state) {
            (Some(s), Some(c)) if k > 0 && s.total_len == k_bytes => ResumableSha256::restore(s)
                .ok()
                .map(|h| (h, crc32fast::Hasher::new_with_initial_len(c, k_bytes))),
            _ => None,
        }
    };
    let (mut sha, mut crc, mut hashed_from) = match restored {
        Some((h, c)) => (h, c, k),
        None => (ResumableSha256::new(), crc32fast::Hasher::new(), 0),
    };
    // Re-read one confirmed segment before the resume point to verify the
    // source did not change (CRC32 comparison).
    let mut start_idx = if hashed_from > 0 { k - 1 } else { 0 };
    let mut opened = open_source(ctx, &source, start_idx * seg_size).await?;
    if opened.start_offset != start_idx * seg_size {
        if opened.start_offset != 0 {
            return Err(TransferError::SourceChanged(
                "server returned an unexpected range".into(),
            ));
        }
        // No Range support: re-read from the beginning, verifying every
        // confirmed segment (no re-upload), recomputing the hashes.
        tracing::info!(file = %ctx.file_id, "source does not support ranges; re-reading from start to resume");
        start_idx = 0;
        sha = ResumableSha256::new();
        crc = crc32fast::Hasher::new();
        hashed_from = 0;
    }
    if let Some(size) = opened.validators.size
        && size != ctx.size
    {
        return Err(TransferError::SourceChanged(format!(
            "size is {size}, expected {}",
            ctx.size
        )));
    }
    match &rec.validators {
        Some(v) if !v.compatible_with(&opened.validators) => {
            return Err(TransferError::SourceChanged(
                "ETag/Last-Modified changed".into(),
            ));
        }
        Some(_) => {}
        None => {
            let id = ctx.file_id.clone();
            let mut v = opened.validators.clone();
            v.size = Some(ctx.size);
            ctx.store.run(move |s| s.set_validators(&id, &v)).await?;
        }
    }

    let cost = ctx.cfg.segment_cost_kib();
    let mut pos = opened.start_offset;
    let mut raw_pos = opened.start_offset;
    let mut leftover = Bytes::new();
    let mut reopens = 0u32;
    let mut sanitizer = (ctx.cfg.obfuscation.should_sanitize_media() && opened.start_offset == 0)
        .then(|| MediaSanitizer::new(ctx.identity.obfuscation_seed.media_uid(&ctx.file_id)));
    // Streaming sample fingerprint runs on the original (unobfuscated) input bytes
    // whenever we read from offset 0.
    let mut sample_hasher =
        (!ctx.is_in_memory && opened.start_offset == 0).then(|| SampleHasher::new(ctx.size));
    // Streaming header probe runs BEFORE MediaSanitizer wipes container Title.
    let mut media_probe = (!ctx.is_in_memory
        && opened.start_offset == 0
        && persisted_media_info.is_none())
    .then(|| {
        let stem = reborn_media::parse::strip_media_extension(&ctx.original_name);
        StreamProbe::new(stem)
    });

    // Pipelined multi-threaded SIMD PAR 2.0 encoding overlapped 100% with
    // download and NNTP posting (zero disk, bounded RAM).
    let (mut par2_tx, par2_handle, par2_skipped, par2_capped) = if ctx.cfg.par2.is_enabled() {
        if opened.start_offset == 0 {
            if let Some(mut enc) = StreamingPar2::new(
                ctx.publish_name.clone(),
                ctx.file_count,
                ctx.size,
                ctx.cfg.segment_size,
                ctx.cfg.par2,
            ) {
                let plan = enc.plan();
                let capped = plan.is_capped();
                if capped {
                    tracing::info!(
                        file = %ctx.file_id,
                        requested_pct = ctx.cfg.par2.redundancy_percent,
                        effective_pct = format!("{:.2}", plan.effective_percent()),
                        recovery_slices = plan.recovery_slices,
                        "PAR2 capped by max_ram_bytes"
                    );
                }
                let (tx, mut rx) = mpsc::channel::<Bytes>(16);
                let stop_par2 = ctx.stop.clone();
                let handle = tokio::task::spawn_blocking(move || {
                    while let Some(chunk) = rx.blocking_recv() {
                        if stop_par2.is_cancelled() {
                            return Ok(Vec::new());
                        }
                        enc.push_bytes(chunk);
                    }
                    if stop_par2.is_cancelled() {
                        return Ok(Vec::new());
                    }
                    enc.finish()
                });
                (Some(tx), Some(handle), false, capped)
            } else {
                let omitted_by_ram =
                    Par2Plan::is_omitted_by_ram(ctx.size, ctx.cfg.segment_size, ctx.cfg.par2);
                if omitted_by_ram {
                    tracing::warn!(
                        file = %ctx.file_id,
                        max_ram_bytes = ctx.cfg.par2.effective_max_ram_bytes(),
                        segment_size = ctx.cfg.segment_size,
                        "PAR2 omitted: max_ram_bytes cannot fit one segment-aligned recovery slice"
                    );
                }
                (None, None, false, omitted_by_ram)
            }
        } else {
            tracing::info!(
                file = %ctx.file_id,
                offset = opened.start_offset,
                "resumed mid-file via Range; skipping PAR2 for this file"
            );
            (None, None, true, false)
        }
    } else {
        (None, None, false, false)
    };

    // Load any previously planned/confirmed segments from `start_idx` once up
    // front so fresh files make zero per-segment SQLite SELECT round-trips and
    // resumes do not load already-skipped prefixes.
    let mut existing_segments: HashMap<u64, SegmentRecord> = {
        let id = ctx.file_id.clone();
        ctx.store
            .run(move |s| s.segments_from(&id, start_idx))
            .await?
            .into_iter()
            .map(|seg| (seg.idx, seg))
            .collect()
    };

    let prefetch_at = if ctx.size <= EARLY_PREFETCH_SMALL_FILE_BYTES {
        start_idx
    } else {
        (ctx.total.saturating_mul(85) / 100).max(start_idx)
    };
    let mut pending_plan: Vec<(SegJob, SegmentRecord)> = Vec::with_capacity(PLAN_BATCH_MAX);
    let flush_queue_threshold = queue_depth / 2;

    for idx in start_idx..ctx.total {
        if idx >= prefetch_at
            && let Some(cb) = on_prefetch.take()
        {
            cb();
        }
        wait_unpaused(ctx).await;
        if ctx.stop.is_cancelled() {
            return Err(TransferError::Cancelled);
        }
        let len = ctx.seg_len(idx) as usize;
        let waited = std::time::Instant::now();
        let permit = tokio::select! {
            p = Arc::clone(&budget).acquire_many_owned(cost) => p.map_err(|_| TransferError::Internal("budget closed".into()))?,
            _ = ctx.stop.cancelled() => return Err(TransferError::Cancelled),
        };
        if let Some(split) = &ctx.cfg.split {
            split.record_blocked(waited.elapsed());
        }
        let mut buf = Vec::with_capacity(len);
        while buf.len() < len {
            if leftover.is_empty() {
                let next = tokio::select! {
                    n = opened.stream.next() => n,
                    _ = ctx.stop.cancelled() => return Err(TransferError::Cancelled),
                };
                match next {
                    Some(Ok(b)) => {
                        if !ctx.is_in_memory {
                            ctx.limits.download.acquire(b.len() as u64).await;
                            ctx.progress
                                .bytes_downloaded
                                .fetch_add(b.len() as u64, Ordering::Relaxed);
                        }
                        let chunk_offset = raw_pos;
                        raw_pos += b.len() as u64;
                        if let Some(sh) = &mut sample_hasher {
                            sh.update(chunk_offset, &b);
                        }
                        if let Some(p) = &mut media_probe {
                            p.push(&b);
                            if p.is_done() {
                                if let Some(info) = p.ready_info() {
                                    if let Ok(json) = serde_json::to_string(&info) {
                                        let id = ctx.file_id.clone();
                                        let _ = ctx
                                            .store
                                            .run(move |s| s.set_file_media_info(&id, &json))
                                            .await;
                                    }
                                    persisted_media_info = Some(info);
                                }
                                media_probe = None;
                            }
                        }
                        if let Some(san) = &mut sanitizer {
                            if san.try_advance_passthrough(b.len()) {
                                leftover = b;
                            } else {
                                let mut out = Vec::with_capacity(b.len());
                                san.push(&b, &mut out);
                                leftover = Bytes::from(out);
                            }
                        } else {
                            leftover = b;
                        }
                    }
                    other => {
                        // On true EOF, flush any trailing bytes buffered by the
                        // container sanitizer before checking for truncation.
                        // Never finish on a premature EOF before `ctx.size`, as
                        // reopening must keep parsing remaining MKV elements.
                        if other.is_none()
                            && raw_pos >= ctx.size
                            && let Some(san) = &mut sanitizer
                        {
                            let mut tail = Vec::new();
                            san.finish(&mut tail);
                            if !tail.is_empty() {
                                leftover = Bytes::from(tail);
                                continue;
                            }
                        }
                        // Stream error or premature end: reopen at `raw_pos`,
                        // unless reopening cannot help (content gone, e.g. an
                        // NZB article missing mid-file, or an account
                        // problem): re-reading would fail at the same place.
                        if let Some(Err(e)) = other {
                            if e.is_permanent() || e.is_account_problem() {
                                return Err(TransferError::Source(e));
                            }
                            tracing::warn!(file = %ctx.file_id, error = %e, "download interrupted");
                        }
                        reopens += 1;
                        if reopens > ctx.cfg.max_source_reopens {
                            return Err(TransferError::Truncated {
                                expected: ctx.size,
                                got: pos,
                            });
                        }
                        ctx.backoff(reopens - 1).await;
                        let o = open_source(ctx, &source, raw_pos).await?;
                        if o.start_offset != raw_pos {
                            // Cannot continue mid-file without ranges; the
                            // file-level retry resumes from the checkpoint.
                            return Err(TransferError::Truncated {
                                expected: ctx.size,
                                got: pos,
                            });
                        }
                        if let Some(v) = &rec.validators
                            && !v.compatible_with(&o.validators)
                        {
                            return Err(TransferError::SourceChanged(
                                "changed while reconnecting".into(),
                            ));
                        }
                        opened = o;
                        continue;
                    }
                }
            }
            let take = (len - buf.len()).min(leftover.len());
            buf.extend_from_slice(&leftover[..take]);
            leftover.advance(take);
            pos += take as u64;
        }
        let mut seg_hasher = crc32fast::Hasher::new();
        seg_hasher.update(&buf);
        let seg_crc = seg_hasher.clone().finalize();
        if idx >= hashed_from {
            sha.update(&buf);
            crc.combine(&seg_hasher);
        }
        let seg_bytes = Bytes::from(buf);
        if let Some(tx) = &par2_tx {
            let sent = tokio::select! {
                r = tx.send(seg_bytes.clone()) => r.is_ok(),
                _ = ctx.stop.cancelled() => return Err(TransferError::Cancelled),
            };
            if !sent {
                par2_tx = None;
            }
        }
        let snapshot = (sha.snapshot(), crc.clone().finalize());
        let existing = existing_segments.remove(&idx);
        if idx < k {
            // Already part of the confirmed prefix: verify CRC32 and confirm
            // the row is actually marked confirmed (defense-in-depth).
            match existing {
                Some(s) if s.crc32 == seg_crc && s.confirmed => continue,
                Some(s) if s.crc32 == seg_crc => {
                    // Unexpected unconfirmed row inside the prefix: reconcile
                    // via STAT instead of skipping it.
                    let job = SegJob {
                        idx,
                        offset: idx * seg_size,
                        data: seg_bytes,
                        crc32: seg_crc,
                        message_id: s.message_id,
                        needs_stat: true,
                        file_crc32: (idx + 1 == ctx.total).then(|| crc.clone().finalize()),
                        snapshot,
                        _permit: permit,
                    };
                    // Posters stop on cancel without closing the queue: a full queue
                    // would block this send forever (e.g. with a throttled upload).
                    let sent = tokio::select! {
                        r = job_tx.send(job) => r.is_ok(),
                        _ = ctx.stop.cancelled() => false,
                    };
                    if !sent {
                        return Err(TransferError::Cancelled);
                    }
                    continue;
                }
                _ => {
                    return Err(TransferError::SourceChanged(format!(
                        "segment {} differs from what was posted",
                        idx + 1
                    )));
                }
            }
        }
        let file_crc32 = (idx + 1 == ctx.total).then(|| crc.clone().finalize());
        match existing {
            Some(s) if s.crc32 != seg_crc => {
                return Err(TransferError::SourceChanged(format!(
                    "segment {} differs from what was planned",
                    idx + 1
                )));
            }
            Some(s) if s.confirmed => {
                flush_planned(ctx, &mut pending_plan, &job_tx).await?;
                let _ = ev_tx.send(Event::Confirmed {
                    idx,
                    len: len as u64,
                    article_bytes: None,
                    snapshot,
                    posted: false,
                });
                continue;
            }
            Some(s) => {
                flush_planned(ctx, &mut pending_plan, &job_tx).await?;
                let job = SegJob {
                    idx,
                    offset: idx * seg_size,
                    data: seg_bytes,
                    crc32: seg_crc,
                    message_id: s.message_id,
                    needs_stat: true,
                    file_crc32,
                    snapshot,
                    _permit: permit,
                };
                let waited = std::time::Instant::now();
                // Posters stop on cancel without closing the queue: a full queue
                // would block this send forever (e.g. with a throttled upload).
                let sent = tokio::select! {
                    r = job_tx.send(job) => r.is_ok(),
                    _ = ctx.stop.cancelled() => false,
                };
                if !sent {
                    return Err(TransferError::Cancelled);
                }
                if let Some(split) = &ctx.cfg.split {
                    split.record_blocked(waited.elapsed());
                }
            }
            None => {
                let domain = if ctx.cfg.obfuscation.is_per_article() {
                    ctx.identity
                        .obfuscation_seed
                        .article_metadata(&ctx.file_id, idx)
                        .message_id_domain
                } else {
                    ctx.identity.message_id_domain.clone()
                };
                let mid = reborn_core::ids::new_message_id(&domain)
                    .map_err(|e| TransferError::Config(e.to_string()))?;
                let seg = SegmentRecord {
                    idx,
                    message_id: mid.clone(),
                    offset: idx * seg_size,
                    len: len as u64,
                    crc32: seg_crc,
                    article_bytes: None,
                    confirmed: false,
                };
                let job = SegJob {
                    idx,
                    offset: idx * seg_size,
                    data: seg_bytes,
                    crc32: seg_crc,
                    message_id: mid,
                    needs_stat: false,
                    file_crc32,
                    snapshot,
                    _permit: permit,
                };
                pending_plan.push((job, seg));
                // Flush immediately whenever the poster queue has spare room
                // (cold start, small files, slow source) so posters never wait;
                // otherwise coalesce up to PLAN_BATCH_MAX segments per commit.
                if pending_plan.len() >= PLAN_BATCH_MAX
                    || idx + 1 == ctx.total
                    || job_tx.capacity() > flush_queue_threshold
                {
                    flush_planned(ctx, &mut pending_plan, &job_tx).await?;
                }
            }
        }
    }
    flush_planned(ctx, &mut pending_plan, &job_tx).await?;
    // Keep the senders until the source is validated when a caller is
    // waiting for a tail handoff. Otherwise let the consumers finish now.
    let tail_senders = if on_read_done.is_some() {
        Some((job_tx, par2_tx))
    } else {
        drop(job_tx);
        drop(par2_tx);
        None
    };

    // The source must not contain more data than announced.
    let extra = if !leftover.is_empty() {
        true
    } else {
        match tokio::time::timeout(Duration::from_secs(5), opened.stream.next()).await {
            Ok(Some(Ok(b))) => !b.is_empty(),
            _ => false,
        }
    };
    if extra {
        return Err(TransferError::SourceChanged(
            "source is larger than announced".into(),
        ));
    }
    if pos != ctx.size {
        return Err(TransferError::Truncated {
            expected: ctx.size,
            got: pos,
        });
    }
    drop(opened);
    if let Some(cb) = on_read_done {
        cb();
    }
    drop(tail_senders);
    let (par2_volumes, par2_skipped) = match par2_handle {
        Some(h) => match h.await {
            Ok(Ok(vols)) => (vols, par2_skipped),
            Ok(Err(e)) => {
                tracing::warn!(file = %ctx.file_id, error = %e, "PAR2 finalization failed; skipping");
                (Vec::new(), true)
            }
            Err(e) => {
                tracing::warn!(file = %ctx.file_id, error = %e, "PAR2 worker panicked; skipping");
                (Vec::new(), true)
            }
        },
        None => (Vec::new(), par2_skipped),
    };
    let media_info = media_probe
        .and_then(StreamProbe::finish)
        .or(persisted_media_info);
    let sample_hash = sample_hasher.and_then(SampleHasher::finalize_hex);
    Ok((
        sha.finalize_hex(),
        sample_hash,
        par2_volumes,
        par2_skipped,
        par2_capped,
        media_info,
    ))
}

/// Zero-disk, zero-copy in-memory [`ByteSource`] streaming a chain of `Bytes`
/// chunks (used to post generated PAR2 volumes without copying them).
struct MemByteSource(Vec<Bytes>);

#[async_trait::async_trait]
impl ByteSource for MemByteSource {
    async fn open(&self, offset: u64) -> Result<OpenedStream, SourceError> {
        let total: u64 = self.0.iter().map(|c| c.len() as u64).sum();
        let start = offset.min(total);
        let mut skip = start as usize;
        let mut chunks: Vec<Result<Bytes, SourceError>> = Vec::with_capacity(self.0.len());
        for c in &self.0 {
            if skip >= c.len() {
                skip -= c.len();
                continue;
            }
            let slice = if skip > 0 {
                let s = c.slice(skip..);
                skip = 0;
                s
            } else {
                c.clone()
            };
            if !slice.is_empty() {
                chunks.push(Ok(slice));
            }
        }
        Ok(OpenedStream {
            start_offset: start,
            range_supported: true,
            validators: Validators {
                size: Some(total),
                ..Default::default()
            },
            name_hints: NameHints::default(),
            stream: Box::pin(futures::stream::iter(chunks)),
        })
    }
}

async fn wait_unpaused(ctx: &Ctx) {
    if !ctx.control.is_paused() {
        return;
    }
    tokio::select! {
        _ = ctx.control.wait_while_paused() => {}
        _ = ctx.stop.cancelled() => {}
    }
}

fn build_article(ctx: &Ctx, job: &SegJob) -> Result<Article, TransferError> {
    let per_article = ctx.cfg.obfuscation.is_per_article().then(|| {
        ctx.identity
            .obfuscation_seed
            .article_metadata(&ctx.file_id, job.idx)
    });
    let yenc_name = per_article
        .as_ref()
        .map_or(ctx.publish_name.as_str(), |m| m.yenc_name.as_str());
    let mut body = Vec::new();
    reborn_yenc::encode_part_with_crc(
        &job.data,
        &reborn_yenc::PartHeader {
            name: yenc_name,
            part: job.idx as u32 + 1,
            total: ctx.total as u32,
            file_size: ctx.size,
            offset: job.offset,
            file_crc32: job.file_crc32,
            line_len: ctx.cfg.line_len,
        },
        job.crc32,
        &mut body,
    )
    .map_err(|e| TransferError::Config(format!("yEnc: {e}")))?;
    let (poster, subject) = match &per_article {
        Some(m) => (m.poster.as_str(), m.subject.clone()),
        None => (
            ctx.identity.poster.as_str(),
            naming::subject(
                &ctx.publish_name,
                ctx.file_index,
                ctx.file_count,
                job.idx as u32 + 1,
                ctx.total as u32,
            ),
        ),
    };
    Article::new(poster, &ctx.groups, &subject, &job.message_id, body)
        .map_err(|e| TransferError::Config(e.to_string()))
}

fn is_duplicate_rejection(e: &NntpError) -> bool {
    matches!(e, NntpError::PostRejected { msg, .. } if {
        let m = msg.to_ascii_lowercase();
        m.contains("435") || m.contains("duplicate") || m.contains("already have")
    })
}

/// Counts an open NNTP connection in [`Progress::connections_open`] for as
/// long as it lives.
/// Declared after the socket in the tuple so the permits are released after
/// the socket is dropped, closed, or returned to the pool.
struct OpenConn {
    progress: Arc<Progress>,
    _split_permit: Option<LimitPermit>,
    _gate_permit: Option<OwnedSemaphorePermit>,
}

impl OpenConn {
    fn new(
        p: &Arc<Progress>,
        split_permit: Option<LimitPermit>,
        gate_permit: Option<OwnedSemaphorePermit>,
    ) -> Self {
        p.connections_open.fetch_add(1, Ordering::Relaxed);
        Self {
            progress: Arc::clone(p),
            _split_permit: split_permit,
            _gate_permit: gate_permit,
        }
    }
}

impl Drop for OpenConn {
    fn drop(&mut self) {
        self.progress
            .connections_open
            .fetch_sub(1, Ordering::Relaxed);
    }
}

/// Delay between the start of consecutive cold posters (26 connections ≈ 0.65 s).
const POSTER_STAGGER: Duration = Duration::from_millis(25);

/// Extra wait after the server says the account has too many connections;
/// gives finishing posters or expiring sessions a moment to free a slot.
const CONNECTION_LIMIT_PAUSE: Duration = Duration::from_secs(2);

/// Maximum time spent sending `QUIT` when discarding a broken or stale socket.
const DISCARD_QUIT_TIMEOUT: Duration = Duration::from_secs(2);

async fn close_conn(conn: &mut Option<(NntpConnection, OpenConn)>) {
    if let Some((c, _open)) = conn.take() {
        let _ = tokio::time::timeout(DISCARD_QUIT_TIMEOUT, c.quit()).await;
    }
}

/// Errors that can occur on the very first command of an idle pooled
/// connection closed or expired by the server before `POST` received `340`.
/// Excludes `AmbiguousPost`, `PostRejected` (`441` after `340`), and
/// `PostingNotPermitted` (`440`).
fn is_pre_post_stale_error(e: &NntpError) -> bool {
    !matches!(
        e,
        NntpError::AmbiguousPost | NntpError::PostRejected { .. } | NntpError::PostingNotPermitted
    )
}

async fn post_loop(
    ctx: &Ctx,
    account: usize,
    cold_stagger: Duration,
    jobs: Arc<AsyncMutex<mpsc::Receiver<SegJob>>>,
    ev_tx: mpsc::UnboundedSender<Event>,
) -> Result<(), TransferError> {
    let mut conn: Option<(NntpConnection, OpenConn)> = None;
    let mut reused = false;
    let mut staggered = false;
    let result = async {
        loop {
            // With a connection split, only `split.upload` posters may hold a
            // connection; the others close theirs and wait for a slot.
            let _slot = match &ctx.cfg.split {
                None => None,
                Some(split) => Some(match split.upload.try_acquire() {
                    Some(slot) => slot,
                    None => {
                        if let Some((c, _)) = conn.take() {
                            c.quit().await;
                        }
                        reused = false;
                        tokio::select! {
                            slot = split.upload.acquire() => slot,
                            _ = ctx.stop.cancelled() => return Ok(()),
                        }
                    }
                }),
            };
            let waited = std::time::Instant::now();
            let job = {
                let mut rx = match jobs.try_lock() {
                    Ok(rx) => rx,
                    Err(_) => {
                        if ctx.conn_gate.is_some() {
                            return_conn(ctx, account, conn.take()).await;
                            reused = false;
                        }
                        jobs.lock().await
                    }
                };
                match rx.try_recv() {
                    Ok(job) => Some(job),
                    Err(mpsc::error::TryRecvError::Disconnected) => None,
                    Err(mpsc::error::TryRecvError::Empty) => {
                        // Other posters may already have dequeued work and
                        // be waiting for this connection, including in the
                        // other job. Return it before waiting on an empty queue.
                        if ctx.conn_gate.is_some() {
                            return_conn(ctx, account, conn.take()).await;
                            reused = false;
                        }
                        tokio::select! {
                            j = rx.recv() => j,
                            _ = ctx.stop.cancelled() => None,
                        }
                    }
                }
            };
            let Some(job) = job else { return Ok(()) };
            if let Some(split) = &ctx.cfg.split {
                split.record_starved(waited.elapsed());
            }
            let article = build_article(ctx, &job)?;
            let SegJob {
                idx,
                data,
                message_id,
                needs_stat,
                snapshot,
                _permit,
                ..
            } = job;
            let raw_len = data.len() as u64;
            // Release raw segment bytes immediately after yEnc encoding so only
            // the encoded article remains in RAM while uploading over the wire.
            drop(data);
            let size = article.size();
            let mut attempt = 0u32;
            let mut check_first = needs_stat;
            let mut retried_stale = false;
            loop {
                // Never start a new POST once stopped (cancel / lease lost).
                if ctx.stop.is_cancelled() {
                    return Ok(());
                }
                let gate_permit = if conn.is_none() {
                    match &ctx.conn_gate {
                        None => None,
                        Some(gate) => Some(tokio::select! {
                            permit = Arc::clone(gate).acquire_owned() => permit.map_err(|_| {
                                TransferError::Internal("connection gate closed".into())
                            })?,
                            _ = ctx.stop.cancelled() => return Ok(()),
                        }),
                    }
                } else {
                    None
                };
                // A gated poster must reuse a pooled socket when available:
                // idle sockets also count toward the server's live limit.
                if conn.is_none()
                    && ctx.cfg.split.is_none()
                    && (!retried_stale || gate_permit.is_some())
                    && let Some(c) = ctx.pool.take(&ctx.accounts[account]).await
                {
                    conn = Some((c, OpenConn::new(&ctx.progress, None, gate_permit)));
                    reused = true;
                    retried_stale = false;
                } else if conn.is_none() {
                    if !staggered && !cold_stagger.is_zero() {
                        staggered = true;
                        tokio::select! {
                            _ = tokio::time::sleep(cold_stagger) => {}
                            _ = ctx.stop.cancelled() => return Ok(()),
                        }
                    }
                    // Never open more connections than the account allows,
                    // not even while connections move between both sides.
                    let token = match &ctx.cfg.split {
                        None => None,
                        Some(split) => Some(tokio::select! {
                            t = split.connections.acquire() => t,
                            _ = ctx.stop.cancelled() => return Ok(()),
                        }),
                    };
                    let connection = NntpConnection::connect_for_posting(&ctx.accounts[account])
                        .await
                        .map(|c| (c, OpenConn::new(&ctx.progress, token, gate_permit)));
                    match connection {
                        Ok(open) => {
                            conn = Some(open);
                            reused = false;
                            staggered = true;
                        }
                        Err(e) if e.is_account_problem() => return Err(e.into()),
                        Err(e) if e.is_connection_limit() => {
                            // Allow reusing a warm connection returned to the
                            // pool by a sibling poster on the next iteration,
                            // even if this poster previously hit a stale socket.
                            retried_stale = false;
                            if ctx.cfg.split.is_none()
                                && ctx.pool.idle_count(&ctx.accounts[account]) > 0
                            {
                                continue;
                            }
                            if ctx.progress.connections_open.load(Ordering::Relaxed) > 0 {
                                // The account has no room for one more connection
                                // (often sessions the server has not expired yet)
                                // but others are posting: wait without using up
                                // attempts. Once the others finish and return
                                // their sockets to the pool, this one takes one.
                                tracing::debug!(
                                    error = %e,
                                    "account connection limit reached; waiting"
                                );
                                ctx.pause(CONNECTION_LIMIT_PAUSE).await;
                                ctx.backoff(attempt.max(1)).await;
                                continue;
                            }
                            if attempt + 1 < ctx.cfg.max_post_attempts {
                                tracing::warn!(error = %e, "NNTP connect failed, retrying");
                                attempt += 1;
                                ctx.pause(CONNECTION_LIMIT_PAUSE).await;
                                ctx.backoff(attempt).await;
                                continue;
                            }
                            return Err(e.into());
                        }
                        Err(e) if e.is_transient() && attempt + 1 < ctx.cfg.max_post_attempts => {
                            tracing::warn!(error = %e, "NNTP connect failed, retrying");
                            attempt += 1;
                            ctx.backoff(attempt).await;
                            continue;
                        }
                        Err(e) => return Err(e.into()),
                    }
                }
                let c = &mut conn.as_mut().expect("connected").0;
                if check_first {
                    match c.stat(&message_id).await {
                        Ok(true) => {
                            reused = false;
                            break;
                        }
                        Ok(false) => {
                            reused = false;
                            check_first = false;
                        }
                        Err(_) if reused && !retried_stale => {
                            // Server closed or expired an idle pooled socket:
                            // close cleanly and open a fresh connection once
                            // before classifying the error.
                            close_conn(&mut conn).await;
                            reused = false;
                            retried_stale = true;
                            continue;
                        }
                        Err(e) if e.is_account_problem() => return Err(e.into()),
                        Err(e) => {
                            close_conn(&mut conn).await;
                            reused = false;
                            attempt += 1;
                            if attempt >= ctx.cfg.max_post_attempts {
                                return Err(e.into());
                            }
                            ctx.backoff(attempt).await;
                            continue;
                        }
                    }
                }
                tokio::select! {
                    _ = ctx.limits.upload.acquire(size) => {}
                    _ = ctx.stop.cancelled() => return Ok(()),
                }
                {
                    let a = &ctx.accounts[account];
                    ctx.limits.note_upload(
                        &crate::limiter::account_key(&a.host, a.username.as_deref()),
                        size,
                    );
                }
                if ctx.stop.is_cancelled() {
                    return Ok(());
                }
                match c.post(&article).await {
                    Ok(()) => {
                        reused = false;
                        break;
                    }
                    Err(e) if is_duplicate_rejection(&e) => {
                        reused = false;
                        // Looks like "Message-ID already exists": confirm with
                        // STAT before counting the segment as published.
                        check_first = true;
                        attempt += 1;
                        if attempt >= ctx.cfg.max_post_attempts {
                            return Err(e.into());
                        }
                        // The article may not be visible to STAT yet right
                        // after the server accepted it: give it time.
                        ctx.backoff(attempt).await;
                    }
                    Err(NntpError::AmbiguousPost) => {
                        reused = false;
                        tracing::warn!(
                            segment = idx + 1,
                            "post outcome unknown; will reconcile with STAT"
                        );
                        close_conn(&mut conn).await;
                        check_first = true;
                        attempt += 1;
                        ctx.progress.post_retries.fetch_add(1, Ordering::Relaxed);
                        if attempt >= ctx.cfg.max_post_attempts {
                            return Err(NntpError::AmbiguousPost.into());
                        }
                        ctx.backoff(attempt).await;
                    }
                    Err(e) if reused && !retried_stale && is_pre_post_stale_error(&e) => {
                        // Pooled socket was closed or expired by the server
                        // before `POST` received `340`: open one fresh
                        // connection before classifying as account/fatal.
                        tracing::debug!(
                            segment = idx + 1,
                            error = %e,
                            "stale pooled NNTP connection; reconnecting"
                        );
                        close_conn(&mut conn).await;
                        reused = false;
                        retried_stale = true;
                    }
                    Err(e) if e.is_account_problem() => return Err(e.into()),
                    Err(e) if e.is_transient() => {
                        reused = false;
                        tracing::warn!(segment = idx + 1, error = %e, "post failed, retrying");
                        close_conn(&mut conn).await;
                        attempt += 1;
                        ctx.progress.post_retries.fetch_add(1, Ordering::Relaxed);
                        if attempt >= ctx.cfg.max_post_attempts {
                            return Err(e.into());
                        }
                        if e.is_connection_limit() {
                            ctx.pause(CONNECTION_LIMIT_PAUSE).await;
                        }
                        ctx.backoff(attempt).await;
                    }
                    Err(e) => return Err(e.into()),
                }
            }
            ctx.progress
                .bytes_uploaded
                .fetch_add(size, Ordering::Relaxed);
            if let Some(sink) = &ctx.upload_sink {
                sink.bytes_uploaded.fetch_add(size, Ordering::Relaxed);
            }
            let _ = ev_tx.send(Event::Confirmed {
                idx,
                len: raw_len,
                article_bytes: Some(size),
                snapshot,
                posted: true,
            });
            drop(article);
            drop(_permit); // releases the memory budget
        }
    }
    .await;
    if result.is_ok() && !ctx.stop.is_cancelled() && ctx.cfg.split.is_none() {
        return_conn(ctx, account, conn).await;
    } else if let Some((c, _open)) = conn {
        c.quit().await;
    }
    result
}

async fn return_conn(ctx: &Ctx, account: usize, conn: Option<(NntpConnection, OpenConn)>) {
    if let Some((c, _open)) = conn {
        let max_idle = ctx.account_limits.get(account).copied().unwrap_or(1);
        ctx.pool.put(&ctx.accounts[account], c, max_idle).await;
    }
}
