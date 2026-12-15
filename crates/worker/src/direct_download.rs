//! Stages direct HTTP volumes locally when the source cannot be consumed by
//! the range based transfer path.

use crate::runner::{WorkerContext, WorkerError};
use futures::StreamExt;
use reborn_providers::ByteSource;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::AsyncWriteExt;
use tokio_util::sync::CancellationToken;

pub(crate) struct DownloadVolume {
    pub name: String,
    pub size: u64,
    pub source: Arc<dyn ByteSource>,
}

#[derive(Debug, Clone, Copy, serde::Serialize)]
pub struct DirectDownloadProgress {
    pub downloaded_bytes: u64,
    pub total_bytes: u64,
    pub bytes_per_second: u64,
}

#[derive(Clone)]
pub struct DirectDownloadControl {
    token: CancellationToken,
    report: Arc<dyn Fn(DirectDownloadProgress) + Send + Sync>,
}

impl DirectDownloadControl {
    pub fn new(
        token: CancellationToken,
        report: impl Fn(DirectDownloadProgress) + Send + Sync + 'static,
    ) -> Self {
        Self {
            token,
            report: Arc::new(report),
        }
    }

    pub(crate) fn check(&self) -> Result<(), WorkerError> {
        if self.token.is_cancelled() {
            return Err(download_cancelled());
        }
        Ok(())
    }

    pub(crate) async fn cancelled(&self) {
        self.token.cancelled().await;
    }
}

pub(crate) fn download_cancelled() -> WorkerError {
    WorkerError::Other("download_cancelled".into())
}

impl Default for DirectDownloadControl {
    fn default() -> Self {
        Self::new(CancellationToken::new(), |_| {})
    }
}

/// Download guarded, range-free sources into a private directory. The
/// directory is automatically removed on any error and retained on success.
pub(crate) async fn stage_volumes(
    ctx: &WorkerContext,
    volumes: Vec<DownloadVolume>,
    control: &DirectDownloadControl,
) -> Result<PathBuf, WorkerError> {
    // Validate the entire set before making a directory or opening a source.
    if volumes.is_empty() {
        return Err(WorkerError::Other("download_invalid_name".into()));
    }
    let mut names = HashSet::with_capacity(volumes.len());
    for volume in &volumes {
        if !portable_name(&volume.name) || !names.insert(collision_key(&volume.name)) {
            return Err(WorkerError::Other("download_invalid_name".into()));
        }
    }
    control.check()?;
    let total_bytes = volumes
        .iter()
        .try_fold(0u64, |total, volume| total.checked_add(volume.size))
        .ok_or_else(|| WorkerError::Other("download_changed".into()))?;
    let mut progress = DirectDownloadProgress {
        downloaded_bytes: 0,
        total_bytes,
        bytes_per_second: 0,
    };
    (control.report)(progress);

    let base = ctx.paths.data_dir.join("direct-downloads");
    tokio::fs::create_dir_all(&base)
        .await
        .map_err(|_| WorkerError::Other("download_disk_failure".into()))?;
    #[cfg(unix)]
    tokio::fs::set_permissions(&base, std::os::unix::fs::PermissionsExt::from_mode(0o700))
        .await
        .map_err(|_| WorkerError::Other("download_disk_failure".into()))?;
    let dir = tempfile::Builder::new()
        .prefix("stage-")
        .tempdir_in(&base)
        .map_err(|_| WorkerError::Other("download_disk_failure".into()))?;

    let mut last_report = Instant::now();
    let mut last_bytes = 0;
    for volume in volumes {
        let opened = tokio::select! {
            biased;
            _ = control.cancelled() => return Err(download_cancelled()),
            result = volume.source.open(0) => result?,
        };
        if opened.start_offset != 0
            || opened
                .validators
                .size
                .is_some_and(|size| size != volume.size)
        {
            return Err(WorkerError::Other("download_changed".into()));
        }

        let path = dir.path().join(&volume.name);
        let mut file = tokio::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .await
            .map_err(|_| WorkerError::Other("download_disk_failure".into()))?;
        let result = async {
            let mut received = 0u64;
            let mut stream = opened.stream;
            loop {
                let item = tokio::select! {
                    biased;
                    _ = control.cancelled() => return Err(download_cancelled()),
                    item = stream.next() => item,
                };
                let Some(item) = item else { break };
                let chunk = item?;
                let len = chunk.len() as u64;
                if received
                    .checked_add(len)
                    .is_none_or(|next| next > volume.size)
                {
                    return Err(WorkerError::Other("download_changed".into()));
                }
                tokio::select! {
                    biased;
                    _ = control.cancelled() => return Err(download_cancelled()),
                    _ = ctx.limits.download.acquire(len) => {}
                }
                file.write_all(&chunk)
                    .await
                    .map_err(|_| WorkerError::Other("download_disk_failure".into()))?;
                received += len;
                progress.downloaded_bytes += len;
                let now = Instant::now();
                let interval = now - last_report;
                if interval >= Duration::from_millis(400) && progress.downloaded_bytes < total_bytes
                {
                    progress.bytes_per_second = ((progress.downloaded_bytes - last_bytes) as f64
                        / interval.as_secs_f64())
                        as u64;
                    (control.report)(progress);
                    last_report = now;
                    last_bytes = progress.downloaded_bytes;
                }
            }
            if received != volume.size {
                return Err(WorkerError::Other("download_changed".into()));
            }
            Ok(())
        }
        .await;
        // Tokio can still be writing in the background when the stream is cancelled.
        let flushed = file.flush().await;
        drop(file);
        result?;
        flushed.map_err(|_| WorkerError::Other("download_disk_failure".into()))?;
    }
    control.check()?;
    progress.bytes_per_second = 0;
    (control.report)(progress);
    Ok(dir.keep())
}

fn portable_name(name: &str) -> bool {
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.ends_with(['.', ' '])
        || name.chars().any(|c| {
            c.is_control() || matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|')
        })
        || Path::new(name).components().count() != 1
    {
        return false;
    }
    let stem = name
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end_matches(' ');
    let upper = stem.to_ascii_uppercase();
    !matches!(upper.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        && !(upper.len() == 4
            && (upper.starts_with("COM") || upper.starts_with("LPT"))
            && matches!(upper.as_bytes()[3], b'1'..=b'9'))
}

fn collision_key(name: &str) -> String {
    name.to_lowercase()
}
