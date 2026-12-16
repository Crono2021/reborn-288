//! Surgical rescue of missing NZB segments between two Usenet servers.
//!
//! When an otherwise-complete NZB misses a small number of segments on a
//! destination backbone (typically due to inter-backbone peering drops, e.g.
//! 20 missing segments out of 100 000), those articles usually still exist on
//! the originating provider. Rather than re-uploading tens of gigabytes,
//! [`rescue_nzb`] checks which segments are missing on the destination with
//! pipelined `STAT`, fetches **only** those missing articles from the source,
//! validates their yEnc integrity (CRC32), re-posts them to the destination
//! preserving the exact original `Message-ID`, and confirms via `STAT` that
//! the destination kept those `Message-ID`s.
//!
//! Note on headers: re-posted `From` and `Subject` headers are reconstructed
//! from the NZB file's metadata (only `BODY` is fetched from `source`, not
//! original `HEAD`/`ARTICLE` headers). Because Usenet downloaders retrieve
//! articles strictly by `Message-ID`, this does not affect downloads or
//! verification.

use reborn_nntp::{Article, NntpConfig, NntpConnection, NntpError, availability};
use reborn_nzb::{Nzb, NzbError, validate_group};
use serde::Serialize;
use std::collections::HashSet;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

/// Default safety cap on missing segments rescued per NZB so an accidentally
/// passed completely-missing / DMCA'd NZB does not trigger a multi-GB upload.
pub const DEFAULT_MAX_RESCUE_SEGMENTS: usize = 1_000;
const FALLBACK_POSTER: &str = "reborn <reborn@reborn.invalid>";
const POST_MAX_ATTEMPTS: u32 = 3;

#[derive(Debug, Clone)]
pub struct RescueConfig {
    /// Parallel NNTP connections used for `STAT` and segment transfer.
    pub connections: usize,
    /// Inspect availability on destination and source without fetching bodies
    /// or posting anything.
    pub dry_run: bool,
    /// Optional newsgroup override when posting (defaults to each NZB file's
    /// own groups).
    pub newsgroups: Option<Vec<String>>,
    /// Refuse to rescue an NZB whose missing count exceeds this cap unless
    /// `None` (unlimited). Ignored during `dry_run`.
    pub max_segments: Option<usize>,
    /// Verify re-posted segments with `STAT` on destination afterwards to
    /// detect servers that silently rewrite client-supplied `Message-ID`s.
    pub verify_after_post: bool,
    /// Pause before a second confirmation `STAT` for freshly posted segments
    /// that did not appear immediately on a reader connection.
    pub verify_retry_delay: Duration,
}

impl Default for RescueConfig {
    fn default() -> Self {
        Self {
            connections: 4,
            dry_run: false,
            newsgroups: None,
            max_segments: Some(DEFAULT_MAX_RESCUE_SEGMENTS),
            verify_after_post: true,
            verify_retry_delay: Duration::from_secs(2),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct RescueOutcome {
    pub total_segments: usize,
    pub already_present: usize,
    pub missing_on_target: usize,
    /// Missing on target and confirmed present on source.
    pub found_on_source: usize,
    /// Missing on both target and source (cannot be rescued from source).
    pub missing_on_source: usize,
    /// Segments accepted by destination (240 or already present on reconcile).
    pub posted: usize,
    /// Segments confirmed present on destination under their original
    /// `Message-ID` via `STAT` after posting.
    pub verified_on_target: usize,
    /// Segments accepted by destination (`240`) whose original `Message-ID`
    /// still returned `430` on `STAT` afterwards (typically means the target
    /// server overwrites client-supplied `Message-ID`s or dropped the post).
    pub message_id_not_preserved: usize,
    /// Segments that failed (e.g. corrupt yEnc on source or permanent reject).
    pub failed: usize,
    /// Total article bytes fetched and re-posted.
    pub bytes_transferred: u64,
    /// Whether this run was a dry run (nothing posted).
    pub dry_run: bool,
    /// Whether post-upload `STAT` confirmation was enabled for this run.
    pub verify_after_post: bool,
}

impl RescueOutcome {
    /// `true` when every segment of the NZB is confirmed available on target
    /// (or accepted by target when `verify_after_post` was disabled).
    pub fn is_complete(&self) -> bool {
        if self.missing_on_target == 0 {
            return true;
        }
        if self.dry_run {
            return false;
        }
        self.missing_on_source == 0
            && self.failed == 0
            && self.message_id_not_preserved == 0
            && self.posted == self.missing_on_target
            && (!self.verify_after_post || self.verified_on_target == self.missing_on_target)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum RescueError {
    #[error("invalid NZB: {0}")]
    InvalidNzb(#[from] NzbError),
    #[error("invalid rescue configuration: {0}")]
    InvalidConfig(String),
    #[error("source NNTP error: {0}")]
    SourceNntp(NntpError),
    #[error("target NNTP error: {0}")]
    TargetNntp(NntpError),
    #[error(
        "{missing} segments missing on target exceeds safety cap ({limit}); \
         raise --max-segments (or 0 for unlimited) if you really want to re-post them"
    )]
    TooManyMissing { missing: usize, limit: usize },
    #[error("cancelled")]
    Cancelled,
}

struct SegmentMeta {
    message_id: String,
    poster: String,
    subject: String,
    groups: Vec<String>,
}

enum TransferResult {
    /// Accepted by target with `240` (still needs post-`STAT` if enabled).
    Posted {
        message_id: String,
        bytes: u64,
        already_verified: bool,
    },
    /// Missing on source when attempting `BODY` (vanished between STAT and BODY).
    MissingOnSource,
    /// Corrupt body on source or non-account rejection on target.
    Failed,
}

/// Checks `nzb` on `target`, downloads missing segments from `source`, and
/// re-posts them to `target` preserving each segment's original `Message-ID`.
pub async fn rescue_nzb(
    nzb: &Nzb,
    source: &NntpConfig,
    target: &NntpConfig,
    cfg: &RescueConfig,
    cancel: CancellationToken,
) -> Result<RescueOutcome, RescueError> {
    nzb.validate()?;
    if source.host.eq_ignore_ascii_case(&target.host)
        && source.port == target.port
        && source.username == target.username
    {
        return Err(RescueError::InvalidConfig(
            "source and target refer to the same NNTP account".into(),
        ));
    }
    if let Some(groups) = &cfg.newsgroups {
        if groups.is_empty() {
            return Err(RescueError::InvalidConfig(
                "at least one newsgroup is required".into(),
            ));
        }
        if let Some(bad) = groups.iter().find(|g| !validate_group(g)) {
            return Err(RescueError::InvalidConfig(format!(
                "invalid newsgroup '{bad}'"
            )));
        }
    }

    let mut seen_ids = HashSet::new();
    let mut segments = Vec::new();
    for file in &nzb.files {
        let groups = cfg
            .newsgroups
            .clone()
            .unwrap_or_else(|| file.groups.clone());
        let poster = sanitize_header(&file.poster, FALLBACK_POSTER);
        for seg in &file.segments {
            if !seen_ids.insert(seg.message_id.clone()) {
                continue;
            }
            let subject = sanitize_header(&file.subject, &seg.message_id);
            segments.push(SegmentMeta {
                message_id: seg.message_id.clone(),
                poster: poster.clone(),
                subject,
                groups: groups.clone(),
            });
        }
    }
    let total_segments = segments.len();
    let all_ids: Vec<String> = segments.iter().map(|s| s.message_id.clone()).collect();
    let stat_conns = cfg.connections.max(1);

    // Phase 1: pipelined STAT on target to locate only the missing segments.
    let target_present = cancellable(
        &cancel,
        availability::stat_all(target, &all_ids, stat_conns),
    )
    .await?
    .map_err(RescueError::TargetNntp)?;

    let missing_indices: Vec<usize> = target_present
        .iter()
        .enumerate()
        .filter_map(|(i, &present)| (!present).then_some(i))
        .collect();
    let missing_on_target = missing_indices.len();
    let already_present = total_segments - missing_on_target;

    if missing_on_target == 0 {
        return Ok(RescueOutcome {
            total_segments,
            already_present,
            dry_run: cfg.dry_run,
            verify_after_post: cfg.verify_after_post,
            ..Default::default()
        });
    }

    if !cfg.dry_run
        && let Some(limit) = cfg.max_segments
        && missing_on_target > limit
    {
        return Err(RescueError::TooManyMissing {
            missing: missing_on_target,
            limit,
        });
    }

    // Phase 2: pipelined STAT on source for the missing segments only.
    let missing_ids: Vec<String> = missing_indices
        .iter()
        .map(|&i| segments[i].message_id.clone())
        .collect();
    let source_present = cancellable(
        &cancel,
        availability::stat_all(source, &missing_ids, stat_conns.min(missing_ids.len())),
    )
    .await?
    .map_err(RescueError::SourceNntp)?;

    let to_rescue: Vec<&SegmentMeta> = missing_indices
        .iter()
        .zip(&source_present)
        .filter_map(|(&idx, &present)| present.then_some(&segments[idx]))
        .collect();
    let found_on_source = to_rescue.len();
    let missing_on_source = missing_on_target - found_on_source;

    if cfg.dry_run || to_rescue.is_empty() {
        return Ok(RescueOutcome {
            total_segments,
            already_present,
            missing_on_target,
            found_on_source,
            missing_on_source,
            dry_run: cfg.dry_run,
            verify_after_post: cfg.verify_after_post,
            ..Default::default()
        });
    }

    // Phase 3: fetch each missing body from source, validate yEnc CRC32, and
    // POST to target with the exact original Message-ID.
    let workers = cfg.connections.clamp(1, to_rescue.len());
    let next = AtomicUsize::new(0);
    let stop = cancel.child_token();
    let fatal: Mutex<Option<RescueError>> = Mutex::new(None);
    let to_rescue_ref = &to_rescue;
    let stop_ref = &stop;
    let fatal_ref = &fatal;

    let tasks = (0..workers).map(|_| async {
        let mut src_conn: Option<NntpConnection> = None;
        let mut dst_conn: Option<NntpConnection> = None;
        let mut results: Vec<TransferResult> = Vec::new();
        loop {
            if stop_ref.is_cancelled() {
                break;
            }
            let idx = next.fetch_add(1, Ordering::Relaxed);
            if idx >= to_rescue_ref.len() {
                break;
            }
            let seg = to_rescue_ref[idx];
            match transfer_one(seg, source, target, &mut src_conn, &mut dst_conn, stop_ref).await {
                Ok(res) => results.push(res),
                Err(err) => {
                    let mut slot = fatal_ref.lock().unwrap();
                    if slot.is_none() {
                        *slot = Some(err);
                    }
                    stop_ref.cancel();
                    break;
                }
            }
        }
        if let Some(c) = src_conn {
            c.quit().await;
        }
        if let Some(c) = dst_conn {
            c.quit().await;
        }
        results
    });

    let batches = futures::future::join_all(tasks).await;
    if let Some(err) = fatal.into_inner().unwrap() {
        return Err(err);
    }
    if cancel.is_cancelled() {
        return Err(RescueError::Cancelled);
    }

    let mut outcome = RescueOutcome {
        total_segments,
        already_present,
        missing_on_target,
        found_on_source,
        missing_on_source,
        dry_run: cfg.dry_run,
        verify_after_post: cfg.verify_after_post,
        ..Default::default()
    };
    let mut needs_verify: Vec<String> = Vec::new();
    for res in batches.into_iter().flatten() {
        match res {
            TransferResult::Posted {
                message_id,
                bytes,
                already_verified,
            } => {
                outcome.posted += 1;
                outcome.bytes_transferred += bytes;
                if already_verified {
                    outcome.verified_on_target += 1;
                } else {
                    needs_verify.push(message_id);
                }
            }
            TransferResult::MissingOnSource => {
                outcome.found_on_source = outcome.found_on_source.saturating_sub(1);
                outcome.missing_on_source += 1;
            }
            TransferResult::Failed => {
                outcome.failed += 1;
            }
        }
    }

    // Phase 4: confirm on target with `STAT` that the server preserved the
    // original Message-IDs (catches providers that silently rewrite IDs on POST).
    if cfg.verify_after_post && !needs_verify.is_empty() {
        let mut flags = cancellable(
            &cancel,
            availability::stat_all(target, &needs_verify, stat_conns.min(needs_verify.len())),
        )
        .await?
        .map_err(RescueError::TargetNntp)?;

        let mut unconfirmed: Vec<String> = needs_verify
            .iter()
            .zip(&flags)
            .filter(|&(_, &ok)| !ok)
            .map(|(id, _)| id.clone())
            .collect();
        let mut verified = flags.iter().filter(|&&ok| ok).count();

        if !unconfirmed.is_empty() && !cfg.verify_retry_delay.is_zero() {
            tokio::select! {
                _ = cancel.cancelled() => return Err(RescueError::Cancelled),
                _ = tokio::time::sleep(cfg.verify_retry_delay) => {}
            }
            flags = cancellable(
                &cancel,
                availability::stat_all(target, &unconfirmed, stat_conns.min(unconfirmed.len())),
            )
            .await?
            .map_err(RescueError::TargetNntp)?;
            verified += flags.iter().filter(|&&ok| ok).count();
            unconfirmed = unconfirmed
                .into_iter()
                .zip(&flags)
                .filter_map(|(id, &ok)| (!ok).then_some(id))
                .collect();
        }

        outcome.verified_on_target += verified;
        outcome.message_id_not_preserved += unconfirmed.len();
    }

    Ok(outcome)
}

async fn transfer_one(
    seg: &SegmentMeta,
    source: &NntpConfig,
    target: &NntpConfig,
    src_conn: &mut Option<NntpConnection>,
    dst_conn: &mut Option<NntpConnection>,
    cancel: &CancellationToken,
) -> Result<TransferResult, RescueError> {
    let body = match fetch_body_with_retries(source, src_conn, &seg.message_id, cancel).await? {
        Some(b) => b,
        None => return Ok(TransferResult::MissingOnSource),
    };
    if let Err(reason) = validate_body(&body) {
        tracing::warn!(
            message_id = %seg.message_id,
            reason = %reborn_core::redact(&reason),
            "skipping corrupt article from source"
        );
        return Ok(TransferResult::Failed);
    }
    let bytes = body.len() as u64;
    let article = Article::new(
        &seg.poster,
        &seg.groups,
        &seg.subject,
        &seg.message_id,
        body,
    )
    .map_err(|e| RescueError::InvalidConfig(e.to_string()))?;

    for attempt in 1..=POST_MAX_ATTEMPTS {
        if cancel.is_cancelled() {
            return Err(RescueError::Cancelled);
        }
        let conn = match dst_conn.as_mut() {
            Some(c) => c,
            None => {
                let c = cancellable(cancel, NntpConnection::connect_for_posting(target))
                    .await?
                    .map_err(RescueError::TargetNntp)?;
                dst_conn.insert(c)
            }
        };
        match cancellable(cancel, conn.post(&article)).await? {
            Ok(()) => {
                return Ok(TransferResult::Posted {
                    message_id: seg.message_id.clone(),
                    bytes,
                    already_verified: false,
                });
            }
            Err(e) if e.is_account_problem() => {
                if let Some(mut c) = dst_conn.take() {
                    c.close().await;
                }
                return Err(RescueError::TargetNntp(e));
            }
            Err(err @ (NntpError::AmbiguousPost | NntpError::PostRejected { code: 441, .. })) => {
                // Connection broke mid-POST or server replied 441 (often duplicate):
                // reconcile with STAT on a fresh connection before retrying/failing.
                if let Some(mut c) = dst_conn.take() {
                    c.close().await;
                }
                if stat_once(target, dst_conn, &seg.message_id, cancel).await? {
                    return Ok(TransferResult::Posted {
                        message_id: seg.message_id.clone(),
                        bytes,
                        already_verified: true,
                    });
                }
                if err.is_transient() && attempt < POST_MAX_ATTEMPTS {
                    backoff(cancel, attempt).await?;
                    continue;
                }
                tracing::warn!(
                    message_id = %seg.message_id,
                    error = %reborn_core::redact(&err.to_string()),
                    "target rejected rescued article"
                );
                return Ok(TransferResult::Failed);
            }
            Err(err) if err.is_transient() && attempt < POST_MAX_ATTEMPTS => {
                if let Some(mut c) = dst_conn.take() {
                    c.close().await;
                }
                backoff(cancel, attempt).await?;
            }
            Err(err) => {
                if let Some(mut c) = dst_conn.take() {
                    c.close().await;
                }
                tracing::warn!(
                    message_id = %seg.message_id,
                    error = %reborn_core::redact(&err.to_string()),
                    "failed to post rescued article"
                );
                return Ok(TransferResult::Failed);
            }
        }
    }
    Ok(TransferResult::Failed)
}

async fn fetch_body_with_retries(
    source: &NntpConfig,
    src_conn: &mut Option<NntpConnection>,
    message_id: &str,
    cancel: &CancellationToken,
) -> Result<Option<Vec<u8>>, RescueError> {
    for attempt in 1..=3u32 {
        if cancel.is_cancelled() {
            return Err(RescueError::Cancelled);
        }
        let conn = match src_conn.as_mut() {
            Some(c) => c,
            None => {
                let c = cancellable(cancel, NntpConnection::connect(source))
                    .await?
                    .map_err(RescueError::SourceNntp)?;
                src_conn.insert(c)
            }
        };
        match cancellable(cancel, conn.body(message_id)).await? {
            Ok(body) => return Ok(Some(body)),
            Err(NntpError::NotFound) if attempt == 1 => {
                // `STAT` just reported this article present; retry once on a
                // fresh connection for servers that fetch spool articles on demand.
                if let Some(mut c) = src_conn.take() {
                    c.close().await;
                }
                backoff(cancel, attempt).await?;
            }
            Err(NntpError::NotFound) => return Ok(None),
            Err(e) if e.is_account_problem() => {
                if let Some(mut c) = src_conn.take() {
                    c.close().await;
                }
                return Err(RescueError::SourceNntp(e));
            }
            Err(e) if e.is_transient() && attempt < 3 => {
                if let Some(mut c) = src_conn.take() {
                    c.close().await;
                }
                backoff(cancel, attempt).await?;
            }
            Err(e) => {
                if let Some(mut c) = src_conn.take() {
                    c.close().await;
                }
                return Err(RescueError::SourceNntp(e));
            }
        }
    }
    Ok(None)
}

async fn stat_once(
    target: &NntpConfig,
    dst_conn: &mut Option<NntpConnection>,
    message_id: &str,
    cancel: &CancellationToken,
) -> Result<bool, RescueError> {
    let conn = match dst_conn.as_mut() {
        Some(c) => c,
        None => {
            let c = cancellable(cancel, NntpConnection::connect_for_posting(target))
                .await?
                .map_err(RescueError::TargetNntp)?;
            dst_conn.insert(c)
        }
    };
    match cancellable(cancel, conn.stat(message_id)).await? {
        Ok(present) => Ok(present),
        Err(e) => {
            if let Some(mut c) = dst_conn.take() {
                c.close().await;
            }
            if e.is_account_problem() {
                Err(RescueError::TargetNntp(e))
            } else {
                Ok(false)
            }
        }
    }
}

fn validate_body(body: &[u8]) -> Result<(), String> {
    if body.is_empty() {
        return Err("empty article body".into());
    }
    match reborn_yenc::decode_part(body) {
        Ok(_) => Ok(()),
        // Non-yEnc articles (e.g. plain-text NFOs in legacy NZBs) have no
        // `=ybegin` line; reject if partial yEnc markers are present (truncated).
        Err(reborn_yenc::YencError::MissingBegin) => {
            if body.windows(6).any(|w| w == b"=yend ") || body.windows(7).any(|w| w == b"=ypart ") {
                Err("truncated yEnc body missing =ybegin".into())
            } else {
                Ok(())
            }
        }
        Err(e) => Err(format!("corrupt yEnc body: {e}")),
    }
}

fn sanitize_header(raw: &str, fallback: &str) -> String {
    let trimmed = raw.trim();
    if !trimmed.is_empty() && reborn_nntp::validate_header_value(trimmed).is_ok() {
        trimmed.to_string()
    } else {
        fallback.to_string()
    }
}

async fn backoff(cancel: &CancellationToken, attempt: u32) -> Result<(), RescueError> {
    tokio::select! {
        _ = cancel.cancelled() => Err(RescueError::Cancelled),
        _ = tokio::time::sleep(Duration::from_millis(500 * u64::from(attempt))) => Ok(()),
    }
}

async fn cancellable<F, T>(cancel: &CancellationToken, fut: F) -> Result<T, RescueError>
where
    F: std::future::Future<Output = T>,
{
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(RescueError::Cancelled),
        res = fut => Ok(res),
    }
}
