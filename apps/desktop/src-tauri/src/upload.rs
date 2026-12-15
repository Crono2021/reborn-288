//! «Subir» tab: uploads files from this computer to the user's Usenet
//! account, with the names the media renamer gives them, and keeps only the
//! manifest in the output folder. The NZB stays in memory. Needs no origin (AllDebrid or NZB
//! account); joined coordinators receive the selected media metadata.
//!
//! The files are identified with the renamer commands on the `upload`
//! scope; these commands start, list, cancel, dismiss and retrieve in-memory NZBs.
//!
//! Besides local files, an item may come from a direct or AllDebrid link or an NZB
//! (`up_add_link`, `up_add_nzb`): its files are streamed to Usenet like
//! «Colaborar» jobs, never downloaded to disk.

use crate::media_renamer::commands::{RenamerState, Snapshot};
use crate::media_renamer::session::{ScanMode, Status, UploadPlan};
use reborn_worker::local_remote::RemoteListing;
use reborn_worker::local_upload::{LocalFile, LocalJob, LocalUploadView};
use reborn_worker::service::{LocalService, Res};
use serde::Serialize;
use std::path::PathBuf;
use std::sync::Arc;
use tauri::State;

const SCOPE: Option<&str> = Some("upload");

#[derive(Serialize)]
pub struct StartReport {
    /// Items whose upload was queued (removed from the list).
    started: Vec<u32>,
    /// Items not queued, with a problem code.
    failed: Vec<(u32, String)>,
    state: Snapshot,
}

/// The job for one item: every file with its normalized name, in the
/// item's folders, posted with `account` (`None` = every upload account).
pub fn job_of(plan: UploadPlan, account: Option<String>) -> LocalJob {
    let (origin, mut remote) = match plan.remote {
        Some((origin, files)) => (Some(origin), files.into_iter().map(Some).collect()),
        None => (None, Vec::new()),
    };
    remote.resize(plan.files.len(), None);
    let mut media_info = plan.media_info;
    LocalJob {
        title: plan.title,
        account,
        files: plan
            .files
            .into_iter()
            .zip(remote)
            .map(|((path, name), remote)| LocalFile {
                // a remote file's stand-in path is never used
                path: if remote.is_some() {
                    PathBuf::new()
                } else {
                    path
                },
                name,
                folder: plan.folder.clone(),
                remote,
                // the analysis is of the first (main) file
                media_info: media_info.take(),
            })
            .collect(),
        metadata: Some(plan.metadata),
        fresh: None,
        remote: origin,
    }
}

#[derive(Serialize)]
pub struct AddReport {
    /// Items added to the list.
    added: usize,
    /// Archives left out: compressed, incomplete or unreadable.
    archives: usize,
    /// Encrypted archives left out: password missing or wrong.
    locked: usize,
    /// Files left out because they are not video (a disc image…): names.
    skipped: Vec<String>,
    /// Archive sets that need additional volumes.
    incomplete: Vec<String>,
    state: Snapshot,
}

#[derive(Default)]
struct Added {
    added: usize,
    archives: usize,
    locked: usize,
    skipped: Vec<String>,
    incomplete: Vec<String>,
}

impl Added {
    async fn report(self, st: &RenamerState) -> Res<AddReport> {
        Ok(AddReport {
            added: self.added,
            archives: self.archives,
            locked: self.locked,
            skipped: self.skipped,
            incomplete: self.incomplete,
            state: st.snapshot_of(SCOPE).await?,
        })
    }
}

async fn add_listing(
    st: &RenamerState,
    listing: RemoteListing,
    mode: ScanMode,
    into: &mut Added,
) -> Res<()> {
    let session = Arc::clone(st.session(SCOPE)?);
    into.archives += listing.archives;
    into.locked += listing.locked;
    for name in &listing.incomplete {
        if into.incomplete.len() < reborn_worker::local_remote::MAX_INCOMPLETE_NAMES
            && !into.incomplete.contains(name)
        {
            into.incomplete.push(name.clone());
        }
    }
    for name in &listing.skipped {
        if into.skipped.len() < reborn_worker::local_remote::MAX_SKIPPED_NAMES
            && !into.skipped.contains(name)
        {
            into.skipped.push(name.clone());
        }
    }
    into.added += tauri::async_runtime::spawn_blocking(move || {
        session.blocking_lock().add_remote(&listing, mode)
    })
    .await
    .map_err(|e| e.to_string())?;
    Ok(())
}

fn password_of(password: Option<String>) -> Option<String> {
    password.filter(|p| !p.is_empty())
}

/// Adds the videos from one or more direct or AllDebrid links to the «Subir» list.
/// The headers are read in streaming.
#[tauri::command]
pub async fn up_add_link(
    app: State<'_, Arc<LocalService>>,
    st: State<'_, RenamerState>,
    link: String,
    mode: ScanMode,
    password: Option<String>,
    direct: Option<bool>,
) -> Res<AddReport> {
    let password = password_of(password);
    let listing = if direct.unwrap_or(false) {
        app.list_remote_direct(&link, password.as_deref()).await?
    } else {
        app.list_remote_link(&link, password.as_deref()).await?
    };
    let mut added = Added::default();
    add_listing(&st, listing, mode, &mut added).await?;
    added.report(&st).await
}

/// Adds the videos of NZB files on this computer to the «Subir» list; they
/// are downloaded from the Usenet download account while uploading.
#[tauri::command]
pub async fn up_add_nzb(
    app: State<'_, Arc<LocalService>>,
    st: State<'_, RenamerState>,
    paths: Vec<String>,
    mode: ScanMode,
) -> Res<AddReport> {
    let mut added = Added::default();
    for p in paths {
        let path = PathBuf::from(&p);
        if !path.is_absolute() {
            return Err("invalid_path".into());
        }
        let listing = app.list_remote_nzb(&path).await?;
        add_listing(&st, listing, mode, &mut added).await?;
    }
    added.report(&st).await
}

/// Adds the videos inside the archives (`.rar` volume sets, `.001` splits)
/// under files or folders of this computer to the «Subir» list. They are
/// read from the volumes while uploading: nothing is extracted to disk.
#[tauri::command]
pub async fn up_add_archives(
    app: State<'_, Arc<LocalService>>,
    st: State<'_, RenamerState>,
    paths: Vec<String>,
    mode: ScanMode,
    password: Option<String>,
) -> Res<AddReport> {
    let paths: Vec<PathBuf> = paths.iter().map(PathBuf::from).collect();
    if paths.iter().any(|p| !p.is_absolute()) {
        return Err("invalid_path".into());
    }
    let password = password_of(password);
    let mut added = Added::default();
    for listing in app.list_disk_archives(&paths, password.as_deref()).await? {
        add_listing(&st, listing, mode, &mut added).await?;
    }
    added.report(&st).await
}

/// Queues the upload of the ready items `ids` of the «Subir» list.
#[tauri::command]
pub async fn up_start(
    app: State<'_, Arc<LocalService>>,
    st: State<'_, RenamerState>,
    ids: Vec<u32>,
    account: Option<String>,
) -> Res<StartReport> {
    let account = account.filter(|a| !a.trim().is_empty());
    let session = st.session(SCOPE)?;
    let jobs: Vec<(u32, Result<LocalJob, String>)> = {
        let s = session.lock().await;
        let views = s.views();
        ids.iter()
            .map(|&id| {
                let job = match views.iter().find(|v| v.id == id) {
                    None => Err("not_in_list".to_string()),
                    Some(v) if v.status != Status::Ready => {
                        Err(v.problem.clone().unwrap_or_else(|| "not_ready".into()))
                    }
                    Some(_) => s.upload_plan(id).map(|p| job_of(p, account.clone())),
                };
                (id, job)
            })
            .collect()
    };
    let mut started = Vec::new();
    let mut failed = Vec::new();
    for (id, job) in jobs {
        match job {
            Ok(job) => match app.upload_local(job).await {
                Ok(_) => started.push(id),
                Err(e) => failed.push((id, e)),
            },
            Err(code) => failed.push((id, code)),
        }
    }
    session.lock().await.remove(&started);
    Ok(StartReport {
        started,
        failed,
        state: st.snapshot_of(SCOPE).await?,
    })
}

/// Uploads of this session, newest first, with live progress.
#[tauri::command]
pub async fn up_list(app: State<'_, Arc<LocalService>>) -> Res<Vec<LocalUploadView>> {
    Ok(app.local_uploads())
}

/// Pauses or resumes one «Subir» upload (its own pause, not «Colaborar»'s).
#[tauri::command]
pub async fn up_pause(app: State<'_, Arc<LocalService>>, id: String, paused: bool) -> Res<bool> {
    Ok(app.local_upload_pause(&id, paused))
}

#[tauri::command]
pub async fn up_cancel(app: State<'_, Arc<LocalService>>, id: String) -> Res<bool> {
    Ok(app.local_upload_cancel(&id))
}

#[tauri::command]
pub async fn up_dismiss(app: State<'_, Arc<LocalService>>, id: String) -> Res<bool> {
    Ok(app.local_upload_dismiss(&id))
}

/// Queues a finished upload again from scratch: new articles, without
/// reusing the previous upload's checkpoints. Returns the new upload id.
#[tauri::command]
pub async fn up_fresh(app: State<'_, Arc<LocalService>>, id: String) -> Res<String> {
    app.upload_local_fresh(&id).await
}

#[tauri::command]
pub async fn up_nzb(app: State<'_, Arc<LocalService>>, id: String) -> Res<Option<String>> {
    Ok(app.local_upload_nzb(&id))
}
