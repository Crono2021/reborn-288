//! Multi-threaded, cache-tiled streaming PAR 2.0 encoder.
//!
//! * **Zero disk**: all recovery data lives in RAM, bounded by the effective
//!   [`Par2Config::max_ram_bytes`] (128 MiB..1 GiB, sized to the machine when
//!   not configured). The finished volumes reuse the very same buffers
//!   ([`Par2Volume::chunks`]), so serialization adds no second copy.
//! * **Input batching**: incoming segments are queued (zero-copy `Bytes`, at
//!   most [`BATCH_SLICES`] input slices, [`BATCH_MAX_BYTES`] and an eighth of
//!   the RAM ceiling per batch, with one batch in flight and one filling) and
//!   multiplied together into their
//!   sub-offset of every recovery slice. Recovery data is far larger than any
//!   CPU cache, so applying one segment at a time streams the whole recovery
//!   set through RAM once per segment; applying a batch keeps each 16 KiB
//!   recovery tile in L1 while every queued input is accumulated into it,
//!   cutting recovery memory traffic by the batch factor. GF(2^16) addition
//!   commutes, so the output is bit-identical to unbatched encoding.
//! * **Parallel**: every batch is split into independent tasks (whole-file
//!   MD5, per-slice MD5 + CRC32, and GF(2^16) multiply-accumulate over
//!   64 KiB recovery blocks x groups of 8 recovery slices) that a persistent
//!   pool pulls from a shared counter while the caller keeps queueing; the
//!   calling thread joins in whenever it has to wait for the pool. All cores
//!   stay busy even with very few recovery slices, and hashing never
//!   serializes the pipeline.
//! * **Robust**: a panic inside a task is caught, the job still completes
//!   (no deadlock) and [`StreamingPar2::finish`] reports the failure instead
//!   of emitting corrupt recovery data.

use crate::gf16::{self, MAX_INPUT_SLICES, MulTable};
use crate::md5::Md5;
use crate::packet::{
    Par2Volume, ProtectedFile, RecoverySlice, build_volumes, compute_recovery_set_id,
    par2_base_name,
};
use crate::ram::default_ram_bytes;
use bytes::Bytes;
use serde::{Deserialize, Serialize};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};

/// Default PAR2 redundancy percentage (5%).
pub const DEFAULT_REDUNDANCY_PERCENT: u8 = 5;
/// Default maximum RAM used for PAR2 recovery data per file (128 MiB):
/// the lower clamp of the automatic, machine-sized default.
pub const DEFAULT_MAX_RAM_BYTES: u64 = 128 * 1024 * 1024;
/// Smallest accepted RAM ceiling when PAR2 is enabled.
pub const MIN_MAX_RAM_BYTES: u64 = 4096;
/// Target upper bound on input slices per file (matches `par2cmdline -b2000`,
/// keeping GF(2^16) work fast and `.par2` index packets compact).
const TARGET_MAX_SLICES: u64 = 2_000;
/// When the RAM ceiling caps the recovery data, slices shrink (down to one
/// segment) until about this many recovery slices fit: each lost article
/// damages one slice, so more, smaller slices repair more lost articles for
/// the same RAM, at a CPU cost proportional to the recovery slice count.
const RAM_BOUND_TARGET_RECOVERY: u64 = 64;
/// Files where a single recovery slice would cost more than this multiple of
/// the requested redundancy are too small to protect proportionately (e.g.
/// one-article files, where 5% cannot repair a lost article): no PAR2.
const MAX_OVERHEAD_FACTOR: u64 = 4;
/// Granularity of recovery storage and of GF tasks (64 KiB).
const BLOCK_BYTES: usize = 64 * 1024;
/// L1-cache tile: each input tile is reused across a group of recovery slices.
const TILE_BYTES: usize = 16 * 1024;
/// Recovery slices updated per GF task (8 x 16 KiB destination tiles stay in L2).
const GROUP: usize = 8;
/// Input slices accumulated before a batch is handed to the pool.
const BATCH_SLICES: usize = 8;
/// Upper bound on queued input bytes per batch (two batches can be alive).
const BATCH_MAX_BYTES: usize = 32 * 1024 * 1024;
/// A batch never holds more than this fraction of the PAR2 RAM ceiling, so
/// the input kept alive by the encoder (two batches) stays within a quarter
/// of [`Par2Config::max_ram_bytes`] on small machines.
const BATCH_RAM_DIVISOR: u64 = 8;
/// Upper bound on queued pieces per batch (pathological tiny chunks).
const BATCH_MAX_PIECES: usize = 4096;
/// Upper bound on worker threads per encoder.
const MAX_WORKERS: usize = 63;

fn default_redundancy() -> u8 {
    DEFAULT_REDUNDANCY_PERCENT
}

/// Configuration for streaming PAR 2.0 generation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Par2Config {
    /// Target recovery percentage (`0` disables PAR2, `1..=100` enables it).
    #[serde(default = "default_redundancy")]
    pub redundancy_percent: u8,
    /// Hard RAM ceiling for PAR2 recovery data per file (bytes). When a large
    /// file's target redundancy would exceed it, the recovery slice count is
    /// capped to fit (see [`Par2Plan::is_capped`]) without touching disk.
    /// `None` (the default): pick the ceiling from the total system RAM as
    /// `clamp(total / 16, 128 MiB, 1 GiB)`; `None` is not serialized, so
    /// saving a loaded config never writes the resolved auto value back as
    /// if it were explicit.
    ///
    /// Older versions always wrote the old fixed default (128 MiB) into the
    /// config file, so that exact value is read back as auto; a user who wants
    /// a fixed ceiling sets any other value.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_max_ram"
    )]
    pub max_ram_bytes: Option<u64>,
}

fn deserialize_max_ram<'de, D>(d: D) -> Result<Option<u64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let v = Option::<u64>::deserialize(d)?;
    Ok(v.filter(|&ram| ram != DEFAULT_MAX_RAM_BYTES))
}

impl Default for Par2Config {
    fn default() -> Self {
        Self {
            redundancy_percent: DEFAULT_REDUNDANCY_PERCENT,
            max_ram_bytes: None,
        }
    }
}

impl Par2Config {
    pub const fn disabled() -> Self {
        Self {
            redundancy_percent: 0,
            max_ram_bytes: None,
        }
    }

    /// Effective RAM ceiling: the configured value, or the machine-sized
    /// default for this host (`clamp(total RAM / 16, 128 MiB, 1 GiB)`).
    pub fn effective_max_ram_bytes(&self) -> u64 {
        self.max_ram_bytes.unwrap_or_else(default_ram_bytes)
    }

    /// Whether `max_ram_bytes` is auto (not explicitly configured).
    pub const fn is_ram_auto(&self) -> bool {
        self.max_ram_bytes.is_none()
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.redundancy_percent > 100 {
            return Err("PAR2 redundancy must be between 0 and 100%".into());
        }
        if let Some(ram) = self.max_ram_bytes
            && self.redundancy_percent > 0
            && ram < MIN_MAX_RAM_BYTES
        {
            return Err("PAR2 max RAM must be at least 4 KiB when enabled".into());
        }
        Ok(())
    }
}

impl Par2Config {
    /// `true` when PAR2 is enabled on this machine. Auto (`None`) RAM is
    /// always at least 128 MiB, hence always enabled.
    pub fn is_enabled(&self) -> bool {
        self.redundancy_percent > 0 && self.effective_max_ram_bytes() >= MIN_MAX_RAM_BYTES
    }
}

/// Planned geometry for one file's PAR 2.0 recovery set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Par2Plan {
    pub slice_size: usize,
    pub input_slices: usize,
    pub recovery_slices: usize,
    /// Recovery slices the requested percentage would need without the RAM cap.
    pub requested_recovery_slices: usize,
}

fn round4(v: u64) -> u64 {
    v.saturating_add(3) & !3
}

/// Conservative upper bound on non-payload RAM held during encoding and
/// serialization (per-slice MD5+CRC32 records, IFSC body + packet, Main /
/// FileDesc / Creator packets, and recovery packet headers).
fn metadata_ram_bytes(input_slices: u64, recovery_slices: u64) -> u64 {
    input_slices
        .saturating_mul(64)
        .saturating_add(recovery_slices.saturating_mul(128))
        .saturating_add(4096)
}

impl Par2Plan {
    /// Computes a spec-compliant PAR 2.0 geometry for `file_size`, with
    /// slices aligned to whole Usenet segments (so one lost article damages at
    /// most one slice) and recovery data plus live metadata strictly bounded by
    /// `cfg.max_ram_bytes`. Returns `None` when PAR2 is disabled, the file is
    /// too small to protect proportionately, or `max_ram_bytes` cannot fit even
    /// one segment-aligned recovery slice plus metadata.
    pub fn compute(file_size: u64, segment_size: u64, cfg: Par2Config) -> Option<Self> {
        if !cfg.is_enabled() || file_size == 0 {
            return None;
        }
        let ram = cfg.effective_max_ram_bytes() & !3;
        let pct = u64::from(cfg.redundancy_percent);
        let seg4 = round4(segment_size.max(4));
        let max_in = MAX_INPUT_SLICES as u64;
        let min_mult_spec = file_size.div_ceil(seg4.saturating_mul(max_in)).max(1);
        let min_slice = seg4.saturating_mul(min_mult_spec).min(round4(file_size));
        if min_slice < 4 || min_slice > ram {
            return None;
        }

        let mult_target = file_size
            .div_ceil(seg4.saturating_mul(TARGET_MAX_SLICES))
            .max(1);
        let slice_t = mult_target.saturating_mul(seg4).min(round4(file_size));
        let input_t = file_size.div_ceil(slice_t);
        let desired_t = (input_t * pct).div_ceil(100).max(1);
        let needed_t = desired_t
            .saturating_mul(slice_t)
            .saturating_add(metadata_ram_bytes(input_t, desired_t));

        let slice = if needed_t <= ram {
            slice_t
        } else {
            // RAM-bound: smaller segment-aligned slices give more recovery
            // slices (more repairable articles) for the same RAM budget, while
            // never shrinking below one segment so metadata cannot explode.
            let mult_ram = (ram / seg4.saturating_mul(RAM_BOUND_TARGET_RECOVERY)).max(1);
            mult_target
                .min(mult_ram)
                .max(min_mult_spec)
                .saturating_mul(seg4)
                .min(round4(file_size))
        };
        if slice < 4 || slice > ram {
            return None;
        }
        let input = file_size.div_ceil(slice);
        if input > max_in {
            return None;
        }
        let fixed_meta = input.saturating_mul(64).saturating_add(4096);
        let avail = ram.checked_sub(fixed_meta)?;
        let desired = (input * pct).div_ceil(100).max(1);
        let max_rec = avail / slice.saturating_add(128);
        let recovery = desired.min(max_rec).min(65_535);
        if recovery == 0 {
            return None;
        }
        let overhead_pct = (recovery * slice).saturating_mul(100);
        if overhead_pct > file_size.saturating_mul(pct * MAX_OVERHEAD_FACTOR) {
            return None;
        }
        Some(Self {
            slice_size: usize::try_from(slice).ok()?,
            input_slices: input as usize,
            recovery_slices: recovery as usize,
            requested_recovery_slices: desired as usize,
        })
    }

    /// Returns `true` when `cfg` is enabled and `file_size` would normally get
    /// PAR2 protection, but `cfg.max_ram_bytes` is too small to fit even one
    /// segment-aligned recovery slice plus metadata.
    pub fn is_omitted_by_ram(file_size: u64, segment_size: u64, cfg: Par2Config) -> bool {
        if !cfg.is_enabled() || file_size == 0 {
            return false;
        }
        if Self::compute(file_size, segment_size, cfg).is_some() {
            return false;
        }
        Self::compute(
            file_size,
            segment_size,
            Par2Config {
                max_ram_bytes: Some(u64::MAX),
                ..cfg
            },
        )
        .is_some()
    }

    /// RAM held by the recovery data (and later by the serialized volumes).
    pub fn ram_bytes(&self) -> u64 {
        self.slice_size as u64 * self.recovery_slices as u64
    }

    /// Conservative upper bound on total PAR2 working RAM (recovery slices
    /// plus slice checksums, IFSC and packet headers). Always `<= max_ram_bytes`.
    pub fn estimated_ram_bytes(&self) -> u64 {
        self.ram_bytes().saturating_add(metadata_ram_bytes(
            self.input_slices as u64,
            self.recovery_slices as u64,
        ))
    }

    /// `true` when `max_ram_bytes` reduced the recovery below the requested %.
    pub fn is_capped(&self) -> bool {
        self.recovery_slices < self.requested_recovery_slices
    }

    /// Actual recovery data as a percentage of the input slices.
    pub fn effective_percent(&self) -> f64 {
        self.recovery_slices as f64 * 100.0 / self.input_slices as f64
    }
}

// ---------------------------------------------------------------------------
// Shared state and task pool.

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

#[derive(Default)]
struct FileHasher {
    md5_full: Md5,
    md5_16k: Md5,
    bytes_seen: u64,
}

impl FileHasher {
    fn update(&mut self, data: &[u8]) {
        if self.bytes_seen < 16_384 {
            let take = ((16_384 - self.bytes_seen) as usize).min(data.len());
            self.md5_16k.update(&data[..take]);
        }
        self.bytes_seen += data.len() as u64;
        self.md5_full.update(data);
    }
}

#[derive(Default)]
struct SliceHasher {
    md5: Md5,
    crc: crc32fast::Hasher,
}

impl SliceHasher {
    fn update(&mut self, data: &[u8]) {
        self.md5.update(data);
        self.crc.update(data);
    }
}

/// Recovery data split in independently lockable 64 KiB blocks: block
/// `r * blocks_per_slice + c` holds bytes `[c * 64 KiB, ...)` of recovery
/// slice `r`. Within one job every block is touched by exactly one task, so
/// the locks are never contended; they only make the sharing safe.
struct Recovery {
    count: usize,
    blocks_per_slice: usize,
    blocks: Vec<Mutex<Vec<u8>>>,
}

impl Recovery {
    fn new(slice_size: usize, count: usize) -> Self {
        let bps = slice_size.div_ceil(BLOCK_BYTES);
        let blocks = (0..count * bps)
            .map(|i| {
                let c = i % bps;
                Mutex::new(vec![0u8; BLOCK_BYTES.min(slice_size - c * BLOCK_BYTES)])
            })
            .collect();
        Self {
            count,
            blocks_per_slice: bps,
            blocks,
        }
    }

    fn block(&self, r: usize, c: usize) -> &Mutex<Vec<u8>> {
        &self.blocks[r * self.blocks_per_slice + c]
    }

    fn groups(&self) -> usize {
        self.count.div_ceil(GROUP)
    }
}

/// One queued piece of a single input slice.
struct Piece {
    /// Bytes to multiply into the recovery slices, starting at `offset`
    /// (always even) within the input slice. May be empty (hash-only piece).
    gf: Bytes,
    offset: usize,
    /// Per-recovery-exponent tables of the input slice `gf` belongs to.
    tables: Arc<[MulTable]>,
    /// Bytes to feed to the hashers (may differ from `gf` around odd boundaries).
    hash: Bytes,
    /// The input slice ends right after this piece's `hash` bytes.
    closes_slice: bool,
}

struct BatchJob {
    /// Pieces in stream order (the hash tasks rely on it).
    pieces: Vec<Piece>,
    /// Recovery blocks `first_block..first_block + blocks` cover every piece.
    first_block: usize,
    blocks: usize,
}

/// Hash tasks per batch: whole-file MD5, then per-slice MD5 + CRC32.
const HASH_TASKS: usize = 2;

enum JobKind {
    Batch(BatchJob),
    PacketHashes { recovery_set_id: [u8; 16] },
}

struct Job {
    kind: JobKind,
    n_tasks: usize,
    next: AtomicUsize,
    remaining: AtomicUsize,
}

struct Ctl {
    generation: u64,
    job: Option<Arc<Job>>,
    shutdown: bool,
}

struct Shared {
    ctl: Mutex<Ctl>,
    work_cv: Condvar,
    done_cv: Condvar,
    recovery: Recovery,
    file_hash: Mutex<FileHasher>,
    slice_hash: Mutex<SliceHasher>,
    /// MD5 + CRC32 of every closed input slice, in order.
    slice_checksums: Mutex<Vec<([u8; 16], u32)>>,
    packet_hashes: Mutex<Vec<Option<[u8; 16]>>>,
    /// Set when any task panicked: the recovery data can no longer be trusted.
    failed: AtomicBool,
    /// Set when the encoder is dropped: pending tasks are abandoned.
    cancel: AtomicBool,
}

fn exec_task(shared: &Shared, job: &Job, t: usize) {
    match &job.kind {
        JobKind::Batch(b) => {
            if t == 0 {
                let mut fh = lock(&shared.file_hash);
                for p in &b.pieces {
                    if !p.hash.is_empty() {
                        fh.update(&p.hash);
                    }
                }
                return;
            }
            if t == 1 {
                let mut sh = lock(&shared.slice_hash);
                for p in &b.pieces {
                    if !p.hash.is_empty() {
                        sh.update(&p.hash);
                    }
                    if p.closes_slice {
                        let done = std::mem::take(&mut *sh);
                        lock(&shared.slice_checksums)
                            .push((done.md5.finalize(), done.crc.finalize()));
                    }
                }
                return;
            }
            let rec = &shared.recovery;
            let groups = rec.groups();
            let t = t - HASH_TASKS;
            let c = b.first_block + t / groups;
            let g = t % groups;
            // Intersection of this block with every queued piece.
            let block_start = c * BLOCK_BYTES;
            let block_end = block_start + BLOCK_BYTES;
            let parts: Vec<(&Piece, usize, usize)> = b
                .pieces
                .iter()
                .filter_map(|p| {
                    let start = p.offset.max(block_start);
                    let end = (p.offset + p.gf.len()).min(block_end);
                    (start < end).then_some((p, start, end))
                })
                .collect();
            let Some(first) = parts.iter().map(|&(_, s, _)| s).min() else {
                return;
            };
            let last = parts.iter().map(|&(_, _, e)| e).max().unwrap_or(first);
            let rs = g * GROUP..((g + 1) * GROUP).min(rec.count);
            let mut guards: Vec<(usize, MutexGuard<'_, Vec<u8>>)> =
                rs.map(|r| (r, lock(rec.block(r, c)))).collect();
            // One destination tile at a time stays in L1 while every queued
            // input that overlaps it is accumulated; the input tiles of the
            // batch stay in L2 across the whole group of recovery slices.
            let mut ts = block_start + (first - block_start) / TILE_BYTES * TILE_BYTES;
            while ts < last {
                let te = ts + TILE_BYTES;
                for (r, dst) in &mut guards {
                    for &(p, start, end) in &parts {
                        let lo = start.max(ts);
                        let hi = end.min(te);
                        if lo >= hi {
                            continue;
                        }
                        let src = &p.gf[lo - p.offset..hi - p.offset];
                        let dlo = lo - block_start;
                        let dhi = dlo + ((src.len() + 1) & !1);
                        gf16::mul_add_table(&mut dst[dlo..dhi], src, &p.tables[*r]);
                    }
                }
                ts = te;
            }
        }
        JobKind::PacketHashes { recovery_set_id } => {
            let rec = &shared.recovery;
            let r = t;
            let mut h = Md5::new();
            h.update(recovery_set_id);
            h.update(b"PAR 2.0\0RecvSlic");
            h.update(&(r as u32).to_le_bytes());
            for c in 0..rec.blocks_per_slice {
                h.update(&lock(rec.block(r, c)));
            }
            lock(&shared.packet_hashes)[r] = Some(h.finalize());
        }
    }
}

fn run_job(shared: &Shared, job: &Job) {
    loop {
        if shared.cancel.load(Ordering::Relaxed) {
            return;
        }
        let t = job.next.fetch_add(1, Ordering::Relaxed);
        if t >= job.n_tasks {
            return;
        }
        if catch_unwind(AssertUnwindSafe(|| exec_task(shared, job, t))).is_err() {
            shared.failed.store(true, Ordering::SeqCst);
        }
        if job.remaining.fetch_sub(1, Ordering::AcqRel) == 1 {
            let _ctl = lock(&shared.ctl);
            shared.done_cv.notify_all();
        }
    }
}

fn worker_main(shared: Arc<Shared>) {
    let mut seen = 0u64;
    loop {
        let job = {
            let mut ctl = lock(&shared.ctl);
            while ctl.generation == seen && !ctl.shutdown {
                ctl = shared.work_cv.wait(ctl).unwrap_or_else(|e| e.into_inner());
            }
            if ctl.shutdown {
                return;
            }
            seen = ctl.generation;
            ctl.job.clone()
        };
        if let Some(job) = job {
            run_job(&shared, &job);
        }
    }
}

struct Pool {
    shared: Arc<Shared>,
    handles: Vec<JoinHandle<()>>,
}

impl Pool {
    fn new(shared: Arc<Shared>, workers: usize) -> Self {
        let mut handles = Vec::with_capacity(workers);
        for w in 0..workers {
            let s = Arc::clone(&shared);
            // If the OS refuses more threads, run with fewer: the calling
            // thread executes every task that no worker picks up.
            match thread::Builder::new()
                .name(format!("reborn-par2-{w}"))
                .spawn(move || worker_main(s))
            {
                Ok(h) => handles.push(h),
                Err(_) => break,
            }
        }
        Self { shared, handles }
    }

    /// Hands a job to the pool without waiting for it. At most one job may be
    /// in flight: [`wait`](Self::wait) for the previous one first.
    fn start(&self, kind: JobKind) -> Option<Arc<Job>> {
        let s = &*self.shared;
        let n_tasks = match &kind {
            JobKind::Batch(b) => HASH_TASKS + b.blocks * s.recovery.groups(),
            JobKind::PacketHashes { .. } => s.recovery.count,
        };
        if n_tasks == 0 {
            return None;
        }
        let job = Arc::new(Job {
            kind,
            n_tasks,
            next: AtomicUsize::new(0),
            remaining: AtomicUsize::new(n_tasks),
        });
        if !self.handles.is_empty() {
            let mut ctl = lock(&s.ctl);
            ctl.job = Some(Arc::clone(&job));
            ctl.generation += 1;
            s.work_cv.notify_all();
        }
        Some(job)
    }

    /// Completes a started job: the calling thread executes every task no
    /// worker has picked up yet, then waits for the rest.
    fn wait(&self, job: &Job) {
        let s = &*self.shared;
        run_job(s, job);
        let mut ctl = lock(&s.ctl);
        while job.remaining.load(Ordering::Acquire) > 0 {
            ctl = s.done_cv.wait(ctl).unwrap_or_else(|e| e.into_inner());
        }
        ctl.job = None;
    }

    /// Runs a job to completion on the pool and the calling thread.
    fn run(&self, kind: JobKind) {
        if let Some(job) = self.start(kind) {
            self.wait(&job);
        }
    }
}

impl Drop for Pool {
    fn drop(&mut self) {
        self.shared.cancel.store(true, Ordering::Relaxed);
        {
            let mut ctl = lock(&self.shared.ctl);
            ctl.shutdown = true;
            ctl.generation += 1;
            self.shared.work_cv.notify_all();
        }
        for h in self.handles.drain(..) {
            let _ = h.join();
        }
    }
}

// ---------------------------------------------------------------------------
// Streaming encoder.

/// Streaming single-pass PAR 2.0 encoder for one file.
pub struct StreamingPar2 {
    publish_name: String,
    base_name: String,
    expected_size: u64,
    plan: Par2Plan,
    pool: Pool,
    bytes_fed: u64,
    overflow: bool,
    slice_idx: usize,
    slice_offset: usize,
    /// Carries 1 byte if a chunk ever ends on an odd offset within a slice.
    pending_odd: Option<u8>,
    /// Per-recovery-exponent tables for the current input slice.
    tables: Option<(usize, Arc<[MulTable]>)>,
    /// Pieces of the batch being filled, in stream order.
    queue: Vec<Piece>,
    queued_bytes: usize,
    /// Queued bytes that trigger handing the batch to the pool.
    batch_bytes: usize,
    /// Batch the pool is still encoding, if any.
    inflight: Option<Arc<Job>>,
}

impl StreamingPar2 {
    /// Creates a new streaming encoder, returning `None` if PAR2 is disabled
    /// or the file gets no recovery set (see [`Par2Plan::compute`]).
    pub fn new(
        publish_name: String,
        file_count: usize,
        file_size: u64,
        segment_size: u64,
        cfg: Par2Config,
    ) -> Option<Self> {
        let plan = Par2Plan::compute(file_size, segment_size, cfg)?;
        let base_name = par2_base_name(&publish_name, file_count);
        let recovery = Recovery::new(plan.slice_size, plan.recovery_slices);
        // Most tasks one batch can produce.
        let max_tasks = HASH_TASKS + recovery.blocks_per_slice * recovery.groups();
        let cpus = thread::available_parallelism().map_or(1, |n| n.get());
        // The calling thread also executes tasks, hence `cpus - 1` workers.
        let workers = cpus
            .saturating_sub(1)
            .min(max_tasks.saturating_sub(1))
            .min(MAX_WORKERS);
        let shared = Arc::new(Shared {
            ctl: Mutex::new(Ctl {
                generation: 0,
                job: None,
                shutdown: false,
            }),
            work_cv: Condvar::new(),
            done_cv: Condvar::new(),
            packet_hashes: Mutex::new(vec![None; plan.recovery_slices]),
            recovery,
            file_hash: Mutex::new(FileHasher::default()),
            slice_hash: Mutex::new(SliceHasher::default()),
            slice_checksums: Mutex::new(Vec::with_capacity(plan.input_slices)),
            failed: AtomicBool::new(false),
            cancel: AtomicBool::new(false),
        });
        Some(Self {
            publish_name,
            base_name,
            expected_size: file_size,
            plan,
            pool: Pool::new(shared, workers),
            bytes_fed: 0,
            overflow: false,
            slice_idx: 0,
            slice_offset: 0,
            pending_odd: None,
            tables: None,
            queue: Vec::new(),
            queued_bytes: 0,
            batch_bytes: plan
                .slice_size
                .saturating_mul(BATCH_SLICES)
                .min(BATCH_MAX_BYTES)
                .min(
                    usize::try_from(cfg.effective_max_ram_bytes() / BATCH_RAM_DIVISOR)
                        .unwrap_or(usize::MAX),
                )
                .max(1),
            inflight: None,
        })
    }

    pub fn plan(&self) -> Par2Plan {
        self.plan
    }

    /// Feeds the next sequential chunk of the file (zero-copy via `Bytes`).
    /// Bytes beyond the announced size are rejected (and make
    /// [`finish`](Self::finish) fail) instead of being encoded.
    pub fn push_bytes(&mut self, mut chunk: Bytes) {
        if self.overflow {
            return;
        }
        if self.bytes_fed + chunk.len() as u64 > self.expected_size {
            self.overflow = true;
            return;
        }
        while !chunk.is_empty() {
            let remaining_in_slice = self.plan.slice_size - self.slice_offset;
            let take = remaining_in_slice.min(chunk.len());
            let piece = chunk.split_to(take);
            self.feed_within_slice(piece);
            if self.queued_bytes >= self.batch_bytes || self.queue.len() >= BATCH_MAX_PIECES {
                self.submit_batch();
            }
        }
    }

    /// Waits for the batch in flight (helping the pool), if any.
    fn wait_inflight(&mut self) {
        if let Some(job) = self.inflight.take() {
            self.pool.wait(&job);
        }
    }

    /// Hands the queued pieces to the pool. Batches run strictly one after
    /// another (the hashers are sequential), so this first waits for the
    /// previous batch; the caller then goes back to queueing.
    fn submit_batch(&mut self) {
        self.wait_inflight();
        if self.queue.is_empty() {
            return;
        }
        let pieces = std::mem::take(&mut self.queue);
        self.queued_bytes = 0;
        let mut first_block = usize::MAX;
        let mut end_block = 0usize;
        for p in pieces.iter().filter(|p| !p.gf.is_empty()) {
            first_block = first_block.min(p.offset / BLOCK_BYTES);
            end_block = end_block.max((p.offset + p.gf.len() - 1) / BLOCK_BYTES + 1);
        }
        let (first_block, blocks) = if first_block == usize::MAX {
            (0, 0)
        } else {
            (first_block, end_block - first_block)
        };
        self.inflight = self.pool.start(JobKind::Batch(BatchJob {
            pieces,
            first_block,
            blocks,
        }));
    }

    fn tables(&mut self) -> Arc<[MulTable]> {
        match &self.tables {
            Some((idx, t)) if *idx == self.slice_idx => Arc::clone(t),
            _ => {
                let t: Arc<[MulTable]> = (0..self.plan.recovery_slices)
                    .map(|e| MulTable::new(gf16::factor(self.slice_idx, e as u32)))
                    .collect();
                self.tables = Some((self.slice_idx, Arc::clone(&t)));
                t
            }
        }
    }

    /// Queues `gf` (at even `offset` of the current input slice) for the
    /// recovery computation and `hash` for the hashers.
    fn encode(&mut self, gf: Bytes, offset: usize, hash: Bytes) {
        debug_assert!(offset.is_multiple_of(2));
        self.bytes_fed += hash.len() as u64;
        self.queued_bytes += gf.len();
        let tables = self.tables();
        self.queue.push(Piece {
            gf,
            offset,
            tables,
            hash,
            closes_slice: false,
        });
    }

    fn feed_within_slice(&mut self, mut piece: Bytes) {
        // An odd byte left by the previous chunk pairs with this one's first
        // byte to keep 16-bit word alignment inside the slice.
        if let Some(prev) = self.pending_odd.take() {
            let first = piece.split_to(1);
            let pair = Bytes::from(vec![prev, first[0]]);
            self.encode(pair, self.slice_offset - 1, first);
            self.slice_offset += 1;
            self.maybe_close_slice();
            if piece.is_empty() {
                return;
            }
        }

        // Common case (Usenet segments are even): the whole piece at once.
        let even = piece.len() & !1;
        if even > 0 {
            let body = piece.split_to(even);
            self.encode(body.clone(), self.slice_offset, body);
            self.slice_offset += even;
            self.maybe_close_slice();
        }

        if !piece.is_empty() {
            debug_assert_eq!(piece.len(), 1);
            self.pending_odd = Some(piece[0]);
            self.encode(Bytes::new(), self.slice_offset, piece);
            self.slice_offset += 1;
            // slice_size is a multiple of 4, so slice_offset cannot equal
            // slice_size right after advancing by 1 from an even offset.
            debug_assert!(self.slice_offset < self.plan.slice_size);
        }
    }

    /// Ends the current input slice after the last queued piece: the slice
    /// hash task records its checksums when it reaches that piece.
    fn close_slice(&mut self) {
        if self.queue.is_empty() {
            self.encode(Bytes::new(), self.slice_offset & !1, Bytes::new());
        }
        if let Some(last) = self.queue.last_mut() {
            debug_assert!(!last.closes_slice);
            last.closes_slice = true;
        }
        self.slice_idx += 1;
        self.slice_offset = 0;
    }

    fn maybe_close_slice(&mut self) {
        if self.slice_offset == self.plan.slice_size {
            self.close_slice();
        }
    }

    fn check_tasks(&self) -> Result<(), String> {
        if self.pool.shared.failed.load(Ordering::SeqCst) {
            return Err("PAR2 encoder task panicked; recovery data discarded".into());
        }
        Ok(())
    }

    /// Finalizes the recovery set and returns the serialized PAR 2.0 volumes
    /// (`<base>.par2` + exponential `<base>.volX+Y.par2`).
    pub fn finish(mut self) -> Result<Vec<Par2Volume>, String> {
        if self.overflow || self.bytes_fed != self.expected_size {
            return Err(format!(
                "PAR2 saw {}{} bytes, expected {}",
                if self.overflow { "more than " } else { "" },
                self.bytes_fed,
                self.expected_size
            ));
        }
        self.check_tasks()?;
        if let Some(last_byte) = self.pending_odd.take() {
            let off = self.slice_offset - 1;
            self.encode(Bytes::from(vec![last_byte]), off, Bytes::new());
        }
        // Drain every queued piece before touching the hashers directly.
        self.submit_batch();
        self.wait_inflight();
        self.check_tasks()?;
        if self.slice_offset > 0 {
            let pad = self.plan.slice_size - self.slice_offset;
            let done = {
                let mut sh = lock(&self.pool.shared.slice_hash);
                sh.md5.update_zeros(pad);
                update_crc_zeros(&mut sh.crc, pad);
                std::mem::take(&mut *sh)
            };
            lock(&self.pool.shared.slice_checksums)
                .push((done.md5.finalize(), done.crc.finalize()));
            self.slice_idx += 1;
            self.slice_offset = 0;
        }
        let slice_checksums = std::mem::take(&mut *lock(&self.pool.shared.slice_checksums));
        if slice_checksums.len() != self.plan.input_slices {
            return Err(format!(
                "PAR2 closed {} slices, expected {}",
                slice_checksums.len(),
                self.plan.input_slices
            ));
        }

        let fh = std::mem::take(&mut *lock(&self.pool.shared.file_hash));
        let file = ProtectedFile {
            file_name: std::mem::take(&mut self.publish_name),
            file_length: self.expected_size,
            hash_16k: fh.md5_16k.finalize(),
            hash_full: fh.md5_full.finalize(),
            slice_checksums,
        };
        let slice_size = self.plan.slice_size as u64;
        let recovery_set_id = compute_recovery_set_id(slice_size, &file);
        // Recovery packet hashes (MD5 over all recovery data) in parallel.
        self.pool.run(JobKind::PacketHashes { recovery_set_id });
        self.check_tasks()?;

        // Move (not copy) the recovery blocks into the packets.
        let shared = &self.pool.shared;
        let rec = &shared.recovery;
        let hashes = std::mem::take(&mut *lock(&shared.packet_hashes));
        let slices = (0..rec.count)
            .map(|r| RecoverySlice {
                blocks: (0..rec.blocks_per_slice)
                    .map(|c| Bytes::from(std::mem::take(&mut *lock(rec.block(r, c)))))
                    .collect(),
                packet_hash: hashes[r],
            })
            .collect();
        Ok(build_volumes(&self.base_name, slice_size, &file, slices))
    }
}

fn update_crc_zeros(hasher: &mut crc32fast::Hasher, mut count: usize) {
    const ZEROS: [u8; 4096] = [0u8; 4096];
    while count > 0 {
        let n = count.min(ZEROS.len());
        hasher.update(&ZEROS[..n]);
        count -= n;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::packet::recovery_packet_hash;

    fn reference_packet_hash(rsid: &[u8; 16], exponent: u32, data: &[u8]) -> [u8; 16] {
        recovery_packet_hash(rsid, exponent, &[Bytes::copy_from_slice(data)])
    }

    const SEG: u64 = 716_800;
    const GIB: u64 = 1 << 30;

    #[test]
    fn plan_respects_ram_budget_and_spec_limits() {
        let cfg = Par2Config {
            redundancy_percent: DEFAULT_REDUNDANCY_PERCENT,
            max_ram_bytes: Some(DEFAULT_MAX_RAM_BYTES), // 5%, 128 MiB
        };

        // One-article files cannot be protected proportionately: no PAR2.
        assert!(Par2Plan::compute(50_000, SEG, cfg).is_none());
        assert!(Par2Plan::compute(SEG, SEG, cfg).is_none());

        // 1 GiB: full 5% fits easily inside 128 MiB, one slice per segment.
        let p_1g = Par2Plan::compute(GIB, SEG, cfg).unwrap();
        assert_eq!(p_1g.slice_size, SEG as usize);
        assert_eq!(p_1g.recovery_slices, 75);
        assert!(!p_1g.is_capped());
        assert!(p_1g.estimated_ram_bytes() <= cfg.effective_max_ram_bytes());

        // 10 GiB: RAM-bound; slices shrink to keep many recovery slices.
        let p_10g = Par2Plan::compute(10 * GIB, SEG, cfg).unwrap();
        assert_eq!(p_10g.slice_size % SEG as usize, 0);
        assert!(p_10g.is_capped());
        assert!(p_10g.recovery_slices >= RAM_BOUND_TARGET_RECOVERY as usize);
        assert!(p_10g.estimated_ram_bytes() <= cfg.effective_max_ram_bytes());

        // 50 GiB: limited by the 32,768-slice spec bound, still >= 60 slices.
        let p_50g = Par2Plan::compute(50 * GIB, SEG, cfg).unwrap();
        assert!(p_50g.input_slices <= MAX_INPUT_SLICES);
        assert_eq!(p_50g.slice_size % SEG as usize, 0);
        assert!(p_50g.recovery_slices >= 60);
        assert!(p_50g.estimated_ram_bytes() <= cfg.effective_max_ram_bytes());

        // Overhead never exceeds 4x the requested percentage.
        for size in [2 * SEG, 5 * SEG, 21 * SEG + 3, 300 * SEG] {
            if let Some(p) = Par2Plan::compute(size, SEG, cfg) {
                assert!(
                    p.ram_bytes() * 100 <= size * 5 * MAX_OVERHEAD_FACTOR,
                    "{size}"
                );
                assert!(
                    p.estimated_ram_bytes() <= cfg.effective_max_ram_bytes(),
                    "{size}"
                );
            }
        }

        // Disabled or empty file -> None
        assert!(Par2Plan::compute(1_000_000, SEG, Par2Config::disabled()).is_none());
        assert!(Par2Plan::compute(0, SEG, cfg).is_none());
        // Tiny RAM (4 KiB): never falls back to tiny sub-segment slices that
        // explode IFSC metadata and cannot repair a single article.
        let tiny = Par2Config {
            redundancy_percent: 5,
            max_ram_bytes: Some(4096),
        };
        assert!(Par2Plan::compute(GIB, SEG, tiny).is_none());
        assert!(Par2Plan::compute(64 * 1024 * 1024, SEG, tiny).is_none());
        assert!(Par2Plan::compute(3 * 1024 * 1024, SEG, tiny).is_none());
        assert!(Par2Plan::is_omitted_by_ram(64 * 1024 * 1024, SEG, tiny));
        assert!(!Par2Plan::is_omitted_by_ram(SEG, SEG, tiny));
    }

    fn sample(len: usize) -> Vec<u8> {
        (0..len)
            .map(|i| ((i.wrapping_mul(73) ^ (i >> 5)) & 0xFF) as u8)
            .collect()
    }

    fn encode_chunks(data: &[u8], seg: u64, cfg: Par2Config, chunk: usize) -> Vec<Vec<u8>> {
        let mut enc = StreamingPar2::new("abc.mkv".into(), 1, data.len() as u64, seg, cfg).unwrap();
        for c in data.chunks(chunk) {
            enc.push_bytes(Bytes::copy_from_slice(c));
        }
        enc.finish().unwrap().iter().map(|v| v.to_vec()).collect()
    }

    #[test]
    fn odd_chunk_splitting_matches_whole_buffer_bit_for_bit() {
        let data = sample(321_987); // odd length, non-multiple of slice_size
        let cfg = Par2Config {
            redundancy_percent: 10,
            max_ram_bytes: Some(16 * 1024 * 1024),
        };
        let whole = encode_chunks(&data, 65_536, cfg, data.len());
        for chunk in [1_009, 65_536, 4_095] {
            assert_eq!(
                whole,
                encode_chunks(&data, 65_536, cfg, chunk),
                "chunk={chunk}"
            );
        }
        // Byte-by-byte and 3-byte feeding (every odd-boundary path).
        let small = sample(30_001);
        let whole = encode_chunks(&small, 4_096, cfg, small.len());
        for chunk in [1, 3] {
            assert_eq!(
                whole,
                encode_chunks(&small, 4_096, cfg, chunk),
                "chunk={chunk}"
            );
        }
    }

    #[test]
    fn slices_spanning_several_blocks_and_segments_match_reference() {
        // 100 KB slices span two 64 KiB blocks; 30 KB chunks span slices.
        let data = sample(2_000_001);
        let cfg = Par2Config {
            redundancy_percent: 100,
            max_ram_bytes: Some(900_000),
        };
        let mut enc =
            StreamingPar2::new("x.bin".into(), 1, data.len() as u64, 100_000, cfg).unwrap();
        let plan = enc.plan();
        assert!(plan.slice_size > BLOCK_BYTES);
        for c in data.chunks(30_001) {
            enc.push_bytes(Bytes::copy_from_slice(c));
        }
        let vols = enc.finish().unwrap();

        // Reference: textbook PAR2 recovery computation, slice by slice.
        let mut expected = vec![vec![0u8; plan.slice_size]; plan.recovery_slices];
        for (i, slice) in data.chunks(plan.slice_size).enumerate() {
            for (e, rec) in expected.iter_mut().enumerate() {
                gf16::mul_add(rec, slice, gf16::factor(i, e as u32));
            }
        }
        let mut got = vec![None; plan.recovery_slices];
        for v in vols.iter().skip(1) {
            let d = v.to_vec();
            let mut p = 0;
            while p < d.len() {
                let len = u64::from_le_bytes(d[p + 8..p + 16].try_into().unwrap()) as usize;
                if &d[p + 48..p + 64] == b"PAR 2.0\0RecvSlic" {
                    let exp = u32::from_le_bytes(d[p + 64..p + 68].try_into().unwrap());
                    let rsid: [u8; 16] = d[p + 32..p + 48].try_into().unwrap();
                    let body = &d[p + 68..p + len];
                    assert_eq!(&d[p + 16..p + 32], &reference_packet_hash(&rsid, exp, body));
                    got[exp as usize] = Some(body.to_vec());
                }
                p += len;
            }
        }
        for (e, rec) in expected.iter().enumerate() {
            assert_eq!(got[e].as_deref(), Some(rec.as_slice()), "exponent {e}");
        }
    }

    #[test]
    fn extra_or_missing_bytes_fail_cleanly() {
        let cfg = Par2Config {
            redundancy_percent: 50,
            max_ram_bytes: Some(1 << 20),
        };
        let data = sample(10_000);
        let mut enc = StreamingPar2::new("a.bin".into(), 1, 10_000, 1_000, cfg).unwrap();
        enc.push_bytes(Bytes::copy_from_slice(&data));
        enc.push_bytes(Bytes::from_static(b"extra"));
        assert!(enc.finish().is_err());

        let mut enc = StreamingPar2::new("a.bin".into(), 1, 10_000, 1_000, cfg).unwrap();
        enc.push_bytes(Bytes::copy_from_slice(&data[..9_999]));
        assert!(enc.finish().is_err());

        // Dropping an unfinished encoder joins its workers without hanging.
        let mut enc = StreamingPar2::new("a.bin".into(), 1, 10_000, 1_000, cfg).unwrap();
        enc.push_bytes(Bytes::copy_from_slice(&data[..5_000]));
        drop(enc);
    }

    #[test]
    fn auto_max_ram_clamps_total_system_ram() {
        use crate::ram::{AUTO_RAM_MAX_BYTES, AUTO_RAM_MIN_BYTES};

        // `set_total_ram_source` takes a plain fn pointer (no captures), and
        // only the first `set` wins per process, so inject one source and
        // exercise the clamp math directly for the other sizes.
        assert!(crate::ram::set_total_ram_source(zero_ram));
        assert_eq!(crate::ram::default_ram_bytes(), AUTO_RAM_MIN_BYTES);

        fn budget(total: u64) -> u64 {
            (total / crate::ram::AUTO_RAM_DIVISOR)
                .clamp(crate::ram::AUTO_RAM_MIN_BYTES, AUTO_RAM_MAX_BYTES)
        }
        assert_eq!(budget(0), 128 * 1024 * 1024);
        assert_eq!(budget(512 * 1024 * 1024), AUTO_RAM_MIN_BYTES);
        // The production machines: ~15.5 GiB -> 1_039_400_960 (~991 MiB),
        // 11 GiB -> 704 MiB.
        assert_eq!(budget(15 * GIB + 500 * 1024 * 1024), 1_039_400_960);
        assert_eq!(budget(11 * GIB), 704 * 1024 * 1024);
        // Huge host: upper clamp.
        assert_eq!(budget(64 * GIB), AUTO_RAM_MAX_BYTES);

        // Explicit config always wins over the machine default.
        let cfg = Par2Config {
            redundancy_percent: 5,
            max_ram_bytes: Some(7 * 1024 * 1024),
        };
        assert_eq!(cfg.effective_max_ram_bytes(), 7 * 1024 * 1024);
        assert!(!cfg.is_ram_auto());
        assert!(Par2Config::default().is_ram_auto());
    }

    fn zero_ram() -> Option<u64> {
        None
    }

    #[test]
    fn auto_ram_lets_large_files_reach_requested_redundancy() {
        // A ~3 GB file at 5% needs ~150 MB of recovery data: capped at the old
        // fixed 128 MiB default, not capped with the auto budget of any of
        // the production machines (>= 704 MiB there; 256 MiB is enough).
        let seg = 768_000u64;
        let size = 3 * GIB + 141_957_412;
        let old = Par2Config {
            redundancy_percent: 5,
            max_ram_bytes: Some(128 * 1024 * 1024),
        };
        assert!(Par2Plan::compute(size, seg, old).unwrap().is_capped());

        // 256 MiB (the auto budget of a 4 GB machine) is enough for the
        // requested 5%: not capped, and the plan stores the full requested
        // recovery. Injection-free (explicit Some) to stay deterministic
        // despite the process-global RAM source.
        let auto = Par2Config {
            redundancy_percent: 5,
            max_ram_bytes: Some(256 * 1024 * 1024),
        };
        assert_eq!(auto.effective_max_ram_bytes(), 256 * 1024 * 1024);
        let plan = Par2Plan::compute(size, seg, auto).unwrap();
        assert!(!plan.is_capped());
        assert_eq!(plan.recovery_slices, plan.requested_recovery_slices);
        assert!(plan.estimated_ram_bytes() <= auto.effective_max_ram_bytes());
    }

    #[test]
    fn max_ram_bytes_serialization_round_trip() {
        // Old versions wrote the old fixed default: it loads as auto.
        let legacy: Par2Config =
            serde_json::from_str(r#"{"redundancy_percent":5,"max_ram_bytes":134217728}"#).unwrap();
        assert!(legacy.is_ram_auto());

        // Any other value is an explicit choice.
        let old: Par2Config =
            serde_json::from_str(r#"{"redundancy_percent":5,"max_ram_bytes":268435456}"#).unwrap();
        assert_eq!(old.max_ram_bytes, Some(256 * 1024 * 1024));

        // Newer config files may omit it entirely: loads as auto.
        let compact: Par2Config = serde_json::from_str(r#"{"redundancy_percent":5}"#).unwrap();
        assert!(compact.is_ram_auto());
        assert_eq!(compact, Par2Config::default());

        // Auto never serializes: saving a loaded config does not persist the
        // machine-resolved value as if the user had configured it.
        let json = serde_json::to_value(Par2Config::default()).unwrap();
        assert_eq!(json, serde_json::json!({"redundancy_percent": 5}));
        let back: Par2Config = serde_json::from_value(json).unwrap();
        assert!(back.is_ram_auto());

        // Explicit value round-trips untouched.
        let json = serde_json::to_value(old).unwrap();
        assert_eq!(json["max_ram_bytes"], 268_435_456u64);
        assert_eq!(serde_json::from_value::<Par2Config>(json).unwrap(), old);
    }
}
