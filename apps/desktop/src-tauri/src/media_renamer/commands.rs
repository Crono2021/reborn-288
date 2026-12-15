//! Tauri commands of the «Renombrador multimedia» tab. They only touch the
//! renamer's own state, its two metadata keys and the files the user picks;
//! nothing here reaches the worker, the coordinator or any upload path.
//!
//! The «Subir» tab identifies its files with the same commands on a second
//! session (`scope: "upload"`), which never renames anything; the upload
//! itself is in [`crate::upload`].

use super::history::HistoryEntry;
use super::mediainfo;
use super::providers::{self, Candidate, Client, Endpoints, Keys, MediaKind};
use super::session::{ItemView, Options, RenameReport, ScanMode, Session};
use reborn_core::Secret;
use reborn_worker::secrets::{LayeredStore, SecretStore};
use serde::Serialize;
use std::path::PathBuf;
use std::sync::Arc;
use tauri::State;
use tokio::sync::Mutex;

type Res<T> = Result<T, String>;

pub const SECRET_TMDB: &str = "media_renamer.tmdb_api_key";
pub const SECRET_TVDB: &str = "media_renamer.tvdb_api_key";
pub const SECRET_TVDB_PIN: &str = "media_renamer.tvdb_pin";

fn err<E: std::fmt::Display>(e: E) -> String {
    reborn_core::redact(&e.to_string())
}

pub struct RenamerState {
    session: Arc<Mutex<Session>>,
    /// Files picked in the «Subir» tab (names are only proposed).
    upload_session: Arc<Mutex<Session>>,
    history_path: PathBuf,
    secrets: Arc<LayeredStore>,
    client: Mutex<Option<Arc<Client>>>,
    /// Which keys exist, cached (reading the keychain is not free).
    keys_cache: std::sync::Mutex<Option<(bool, bool, bool)>>,
}

impl RenamerState {
    pub fn new(secrets: Arc<LayeredStore>, history_path: PathBuf) -> Self {
        Self {
            session: Arc::new(Mutex::new(Session::with_history(history_path.clone()))),
            upload_session: Arc::new(Mutex::new(Session::for_upload())),
            history_path,
            secrets,
            client: Mutex::new(None),
            keys_cache: std::sync::Mutex::new(None),
        }
    }

    fn secret(&self, name: &str) -> Option<Secret> {
        self.secrets
            .get(name)
            .ok()
            .flatten()
            .filter(|s| !s.is_empty())
    }

    async fn client(&self) -> Res<Arc<Client>> {
        let mut c = self.client.lock().await;
        if let Some(c) = c.as_ref() {
            return Ok(Arc::clone(c));
        }
        let keys = Keys {
            tmdb: self.secret(SECRET_TMDB),
            tvdb: self.secret(SECRET_TVDB),
            tvdb_pin: self.secret(SECRET_TVDB_PIN),
        };
        let client = Arc::new(Client::new(Endpoints::default(), keys).map_err(err)?);
        *c = Some(Arc::clone(&client));
        Ok(client)
    }

    fn keys_view(&self) -> KeysView {
        let mut cache = self.keys_cache.lock().unwrap_or_else(|e| e.into_inner());
        let (tmdb, tvdb, tvdb_pin) = *cache.get_or_insert_with(|| {
            (
                self.secret(SECRET_TMDB).is_some(),
                self.secret(SECRET_TVDB).is_some(),
                self.secret(SECRET_TVDB_PIN).is_some(),
            )
        });
        KeysView {
            tmdb,
            tvdb,
            tvdb_pin,
        }
    }

    /// The renamer's session, or the «Subir» tab's with `scope: "upload"`.
    pub(crate) fn session(&self, scope: Option<&str>) -> Res<&Arc<Mutex<Session>>> {
        match scope {
            None | Some("renamer") => Ok(&self.session),
            Some("upload") => Ok(&self.upload_session),
            Some(_) => Err("invalid_scope".into()),
        }
    }

    pub(crate) async fn snapshot_of(&self, scope: Option<&str>) -> Res<Snapshot> {
        let keys = self.keys_view();
        let s = self.session(scope)?.lock().await;
        Ok(Snapshot {
            items: s.views(),
            options: s.options.clone(),
            can_undo: s.can_undo(),
            keys,
            mediainfo_library: mediainfo::ffi::library_path(),
            mediainfo_version: mediainfo::ffi::version(),
        })
    }

    async fn snapshot(&self) -> Snapshot {
        match self.snapshot_of(None).await {
            Ok(s) => s,
            Err(_) => unreachable!("the renamer scope always exists"),
        }
    }
}

/// Which keys are configured (never the keys themselves).
#[derive(Serialize)]
pub struct KeysView {
    tmdb: bool,
    tvdb: bool,
    tvdb_pin: bool,
}

#[derive(Serialize)]
pub struct Snapshot {
    items: Vec<ItemView>,
    options: Options,
    can_undo: bool,
    keys: KeysView,
    /// Where libmediainfo was loaded from; `None` = built-in reader only.
    mediainfo_library: Option<String>,
    /// e.g. `MediaInfoLib - v22.12`.
    mediainfo_version: Option<String>,
}

#[derive(Serialize)]
pub struct WithReport {
    report: RenameReport,
    state: Snapshot,
}

fn absolute(p: &str) -> Res<PathBuf> {
    let path = PathBuf::from(p);
    if !path.is_absolute() {
        return Err("invalid_path".into());
    }
    Ok(path)
}

#[tauri::command]
pub async fn mr_state(st: State<'_, RenamerState>, scope: Option<String>) -> Res<Snapshot> {
    st.snapshot_of(scope.as_deref()).await
}

#[tauri::command]
pub async fn mr_scan(
    st: State<'_, RenamerState>,
    paths: Vec<String>,
    mode: ScanMode,
    scope: Option<String>,
) -> Res<Snapshot> {
    let paths = paths.iter().map(|p| absolute(p)).collect::<Res<Vec<_>>>()?;
    let session = Arc::clone(st.session(scope.as_deref())?);
    tauri::async_runtime::spawn_blocking(move || session.blocking_lock().scan(&paths, mode))
        .await
        .map_err(err)?;
    st.snapshot_of(scope.as_deref()).await
}

#[tauri::command]
pub async fn mr_clear(st: State<'_, RenamerState>, scope: Option<String>) -> Res<Snapshot> {
    st.session(scope.as_deref())?.lock().await.clear();
    st.snapshot_of(scope.as_deref()).await
}

#[tauri::command]
pub async fn mr_remove(
    st: State<'_, RenamerState>,
    ids: Vec<u32>,
    scope: Option<String>,
) -> Res<Snapshot> {
    st.session(scope.as_deref())?.lock().await.remove(&ids);
    st.snapshot_of(scope.as_deref()).await
}

#[tauri::command]
pub async fn mr_identify(
    st: State<'_, RenamerState>,
    ids: Vec<u32>,
    scope: Option<String>,
) -> Res<Snapshot> {
    let session = st.session(scope.as_deref())?;
    let client = st.client().await?;
    Session::identify(session, &client, &ids)
        .await
        .map_err(err)?;
    st.snapshot_of(scope.as_deref()).await
}

#[tauri::command]
pub async fn mr_search(
    st: State<'_, RenamerState>,
    id: u32,
    kind: MediaKind,
    query: String,
    year: Option<i32>,
    scope: Option<String>,
) -> Res<Snapshot> {
    let session = st.session(scope.as_deref())?;
    let client = st.client().await?;
    Session::search(session, &client, id, kind, &query, year.unwrap_or(0))
        .await
        .map_err(err)?;
    st.snapshot_of(scope.as_deref()).await
}

#[tauri::command]
pub async fn mr_choose(
    st: State<'_, RenamerState>,
    ids: Vec<u32>,
    candidate: Candidate,
    scope: Option<String>,
) -> Res<Snapshot> {
    let session = st.session(scope.as_deref())?;
    let client = st.client().await?;
    Session::choose(session, &client, &ids, candidate)
        .await
        .map_err(err)?;
    st.snapshot_of(scope.as_deref()).await
}

#[tauri::command]
pub async fn mr_set_episode(
    st: State<'_, RenamerState>,
    id: u32,
    season: i32,
    episodes: Vec<i32>,
    scope: Option<String>,
) -> Res<Snapshot> {
    st.session(scope.as_deref())?
        .lock()
        .await
        .set_episode(id, season, episodes);
    st.snapshot_of(scope.as_deref()).await
}

/// Hand-set audio languages of an item (empty: back to the detected ones).
#[tauri::command]
pub async fn mr_set_languages(
    st: State<'_, RenamerState>,
    id: u32,
    languages: Vec<String>,
    scope: Option<String>,
) -> Res<Snapshot> {
    st.session(scope.as_deref())?
        .lock()
        .await
        .set_languages(id, languages)?;
    st.snapshot_of(scope.as_deref()).await
}

#[tauri::command]
pub async fn mr_set_kind(
    st: State<'_, RenamerState>,
    id: u32,
    kind: MediaKind,
    scope: Option<String>,
) -> Res<Snapshot> {
    st.session(scope.as_deref())?
        .lock()
        .await
        .set_kind(id, kind);
    st.snapshot_of(scope.as_deref()).await
}

#[tauri::command]
pub async fn mr_set_options(st: State<'_, RenamerState>, options: Options) -> Res<Snapshot> {
    if let Some(root) = options.tv_root.as_deref().filter(|r| !r.trim().is_empty()) {
        absolute(root)?;
    }
    st.session.lock().await.options = options;
    Ok(st.snapshot().await)
}

#[tauri::command]
pub async fn mr_rename(st: State<'_, RenamerState>, ids: Vec<u32>) -> Res<WithReport> {
    let session = Arc::clone(&st.session);
    let report = tauri::async_runtime::spawn_blocking(move || session.blocking_lock().rename(&ids))
        .await
        .map_err(err)?;
    Ok(WithReport {
        report,
        state: st.snapshot().await,
    })
}

#[tauri::command]
pub async fn mr_undo(st: State<'_, RenamerState>) -> Res<WithReport> {
    let session = Arc::clone(&st.session);
    let report = tauri::async_runtime::spawn_blocking(move || session.blocking_lock().undo())
        .await
        .map_err(err)?;
    Ok(WithReport {
        report,
        state: st.snapshot().await,
    })
}

/// Recent persistent rename/undo history entries (newest first), read off
/// disk without holding the session mutex.
#[tauri::command]
pub async fn mr_history(
    st: State<'_, RenamerState>,
    limit: Option<usize>,
) -> Res<Vec<HistoryEntry>> {
    let path = st.history_path.clone();
    let max = limit.unwrap_or(100).min(1000);
    tauri::async_runtime::spawn_blocking(move || super::history::read_recent(&path, max))
        .await
        .map_err(err)
}

/// Stores or clears (empty value) one of the renamer's keys. Write-only.
#[tauri::command]
pub async fn mr_set_key(st: State<'_, RenamerState>, kind: String, value: String) -> Res<Snapshot> {
    let (name, valid): (&str, fn(&str) -> bool) = match kind.as_str() {
        "tmdb" => (SECRET_TMDB, providers::valid_tmdb_key),
        "tvdb" => (SECRET_TVDB, providers::valid_tvdb_key),
        "tvdb_pin" => (SECRET_TVDB_PIN, |p: &str| {
            (1..=64).contains(&p.trim().len())
                && p.trim().bytes().all(|b| b.is_ascii_alphanumeric())
        }),
        _ => return Err("invalid_kind".into()),
    };
    let value = Secret::new(value.trim());
    if value.is_empty() {
        st.secrets.delete(name).map_err(err)?;
    } else {
        if !valid(value.expose()) {
            return Err("invalid_key".into());
        }
        st.secrets.set(name, &value).map_err(err)?;
    }
    // the next request logs in with the new keys
    *st.client.lock().await = None;
    *st.keys_cache.lock().unwrap_or_else(|e| e.into_inner()) = None;
    Ok(st.snapshot().await)
}
