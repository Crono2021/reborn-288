//! Streaming transfer engine.
//!
//! Flow: `ByteSource` (HTTP stream) → bounded RAM buffers → segments →
//! yEnc → NNTP POST → NZB. Only metadata (checkpoints, Message-IDs, hash
//! states, NZB) is persisted; file content never touches the disk.

pub mod checkpoint;
pub mod control;
pub mod engine;
pub mod job;
pub mod limiter;
pub mod naming;
pub mod pool;
pub mod rescue;
pub mod restore;
pub mod split;
pub mod verify;

pub use checkpoint::{
    CheckpointStore, PRUNE_COMPLETED_AFTER_SECS, PRUNE_IN_PROGRESS_AFTER_SECS, PosterIdentity,
    PruneStats,
};
pub use control::{Progress, ProgressSnapshot, TransferControl};
pub use engine::{Engine, EngineConfig, FileInput, FileOutcome, TransferError};
pub use job::{
    JobHooks, JobOutcome, OnFinalize, transfer_job, transfer_job_with_hooks,
    transfer_job_with_observer,
};
pub use limiter::{Limits, RateLimiter, account_key};
pub use pool::NntpPool;
pub use reborn_obfuscate::{ObfuscationConfig, ObfuscationProfile};
pub use reborn_par2::{Par2Config, Par2Volume};
pub use split::{ConnectionSplit, DynamicLimit};
