//! Desktop shell: exposes the worker runtime to the UI as Tauri commands.
//!
//! The app only collaborates with a coordinator: the user configures where
//! content comes from (AllDebrid or a Usenet account), where it is published
//! (a Usenet account) and an uploader token; the worker then runs on its own.
//!
//! Security notes:
//! * Secrets flow UI → backend only (when the user types them). No command
//!   returns a secret; the UI only learns whether one is configured.
//! * The coordinator cannot reach this process except through the worker's
//!   own pull loop (no inbound ports, no remote commands).
//! * Capabilities restrict the webview to these commands.

mod media_renamer;
mod requests;
mod upload;

use reborn_worker::WorkerConfig;
use reborn_worker::service::{LocalService, Overview, Res};
use std::sync::Arc;
use tauri::menu::{Menu, MenuItem};
use tauri::tray::TrayIconBuilder;
use tauri::{AppHandle, Manager, State, WindowEvent};

#[tauri::command]
async fn overview(app: State<'_, Arc<LocalService>>) -> Res<Overview> {
    app.overview().await
}

/// Collaborators, ranking and catalog progress. `None` when not joined to a
/// coordinator or when the coordinator is older. The nick is shared first
/// if the coordinator does not have it yet.
#[tauri::command]
async fn network_community(
    app: State<'_, Arc<LocalService>>,
) -> Res<Option<reborn_protocol::CommunityOverview>> {
    app.network_community().await
}

#[tauri::command]
async fn get_config(app: State<'_, Arc<LocalService>>) -> Res<WorkerConfig> {
    app.get_config().await
}

/// Saves the configuration. With `restart`, the worker is restarted so it
/// uses new accounts right away (it only reads them when it starts).
#[tauri::command]
async fn save_config(
    app: State<'_, Arc<LocalService>>,
    config: WorkerConfig,
    restart: Option<bool>,
) -> Res<()> {
    app.save_config(config, restart).await
}

/// Stores a secret typed by the user. `kind`: "alldebrid" | "usenet" | "proxy".
#[tauri::command]
async fn set_secret(
    app: State<'_, Arc<LocalService>>,
    kind: String,
    profile: Option<String>,
    value: String,
) -> Res<()> {
    app.set_secret(kind, profile, value).await
}

#[tauri::command]
async fn check_network_proxy(
    app: State<'_, Arc<LocalService>>,
    provider: String,
) -> Res<reborn_worker::ProxyCheck> {
    app.check_network_proxy(provider).await
}

#[tauri::command]
async fn check_alldebrid(app: State<'_, Arc<LocalService>>) -> Res<serde_json::Value> {
    app.check_alldebrid().await
}

/// Checks a Usenet account: the one named `profile`, or the main one of
/// `role`: "destination" (default) or "source".
#[tauri::command]
async fn check_usenet(
    app: State<'_, Arc<LocalService>>,
    role: Option<String>,
    profile: Option<String>,
) -> Res<reborn_nntp::ConnectionCheck> {
    app.check_usenet(role, profile).await
}

#[tauri::command]
async fn set_manual_pause(app: State<'_, Arc<LocalService>>, paused: bool) -> Res<()> {
    app.set_manual_pause(paused).await
}

#[tauri::command]
async fn reset_upload_cap(app: State<'_, Arc<LocalService>>) -> Res<()> {
    app.reset_upload_cap().await
}

/// Joins the coordinator with an uploader token and starts working.
#[tauri::command]
async fn coordinator_join(
    app: State<'_, Arc<LocalService>>,
    url: String,
    token: String,
    name: String,
    consent: bool,
) -> Res<String> {
    app.coordinator_join(url, token, name, consent).await
}

#[tauri::command]
async fn coordinator_set_url(app: State<'_, Arc<LocalService>>, url: String) -> Res<()> {
    app.coordinator_set_url(url).await
}

#[tauri::command]
async fn coordinator_leave(app: State<'_, Arc<LocalService>>) -> Res<()> {
    app.coordinator_leave().await
}

#[tauri::command]
async fn worker_start(app: State<'_, Arc<LocalService>>) -> Res<()> {
    app.worker_start().await
}

#[tauri::command]
async fn worker_stop(app: State<'_, Arc<LocalService>>) -> Res<()> {
    app.worker_stop().await
}

#[tauri::command]
async fn update_status(app: State<'_, Arc<LocalService>>) -> Res<reborn_updater::UpdateStatus> {
    app.update_status().await
}

#[tauri::command]
async fn update_check(app: State<'_, Arc<LocalService>>) -> Res<reborn_updater::UpdateStatus> {
    app.update_check().await
}

#[tauri::command]
async fn update_apply(app: State<'_, Arc<LocalService>>) -> Res<reborn_updater::UpdateStatus> {
    app.update_apply().await
}

fn show_window(app: &AppHandle) {
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.show();
        let _ = w.set_focus();
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_env("REBORN_LOG")
                .unwrap_or_else(|_| "info".into()),
        )
        .try_init();
    let state = match LocalService::new() {
        Ok(s) => Arc::new(s),
        Err(e) => {
            eprintln!("cannot start: {e}");
            std::process::exit(1);
        }
    };
    tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, _, _| {
            show_window(app)
        }))
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_dialog::init())
        .manage(Arc::clone(&state))
        .manage(upload::DirectDownload::default())
        .manage(media_renamer::commands::RenamerState::new(
            state.secrets(),
            state.data_dir().join("renamer-history.jsonl"),
        ))
        .setup(move |app| {
            // the renamer's bundled libmediainfo (absent in dev builds)
            if let Ok(dir) = app.path().resource_dir() {
                media_renamer::mediainfo::ffi::set_bundled_dir(dir.join("mediainfo"));
            }
            let english = tauri::async_runtime::block_on(state.get_config())?.language == "en";
            let label = |es: &'static str, en: &'static str| if english { en } else { es };
            let show = MenuItem::with_id(
                app,
                "show",
                label("Abrir reborn", "Open reborn"),
                true,
                None::<&str>,
            )?;
            let pause =
                MenuItem::with_id(app, "pause", label("Pausar", "Pause"), true, None::<&str>)?;
            let resume = MenuItem::with_id(
                app,
                "resume",
                label("Reanudar", "Resume"),
                true,
                None::<&str>,
            )?;
            let quit = MenuItem::with_id(app, "quit", label("Salir", "Quit"), true, None::<&str>)?;
            let menu = Menu::with_items(app, &[&show, &pause, &resume, &quit])?;
            let tray_state = Arc::clone(&state);
            let mut tray = TrayIconBuilder::new()
                .menu(&menu)
                .tooltip("reborn")
                .on_menu_event(move |app, e| match e.id.as_ref() {
                    "show" => show_window(app),
                    "pause" | "resume" => {
                        let paused = e.id.as_ref() == "pause";
                        let s = Arc::clone(&tray_state);
                        tauri::async_runtime::spawn(async move {
                            let _ = s.set_manual_pause(paused).await;
                        });
                    }
                    "quit" => app.exit(0),
                    _ => {}
                });
            if let Some(icon) = app.default_window_icon() {
                tray = tray.icon(icon.clone());
            }
            tray.build(app)?;
            // Everything configured: start working right away.
            let s = Arc::clone(&state);
            tauri::async_runtime::spawn(async move {
                if let Err(e) = s.auto_start().await {
                    tracing::warn!(error = %e, "worker did not start");
                }
            });
            Ok(())
        })
        .on_window_event(|window, event| {
            // Closing the window keeps the worker running in the tray.
            if let WindowEvent::CloseRequested { api, .. } = event {
                let _ = window.hide();
                api.prevent_close();
            }
        })
        .invoke_handler(tauri::generate_handler![
            overview,
            network_community,
            get_config,
            save_config,
            set_secret,
            check_network_proxy,
            check_alldebrid,
            check_usenet,
            set_manual_pause,
            reset_upload_cap,
            coordinator_join,
            coordinator_set_url,
            coordinator_leave,
            worker_start,
            worker_stop,
            update_status,
            update_check,
            update_apply,
            media_renamer::commands::mr_state,
            media_renamer::commands::mr_scan,
            media_renamer::commands::mr_clear,
            media_renamer::commands::mr_remove,
            media_renamer::commands::mr_identify,
            media_renamer::commands::mr_search,
            media_renamer::commands::mr_choose,
            media_renamer::commands::mr_set_episode,
            media_renamer::commands::mr_set_kind,
            media_renamer::commands::mr_set_languages,
            media_renamer::commands::mr_set_options,
            media_renamer::commands::mr_rename,
            media_renamer::commands::mr_undo,
            media_renamer::commands::mr_history,
            media_renamer::commands::mr_set_key,
            upload::up_start,
            upload::up_list,
            upload::up_pause,
            upload::up_cancel,
            upload::up_dismiss,
            upload::up_fresh,
            upload::up_add_link,
            upload::up_cancel_direct_download,
            upload::up_add_nzb,
            upload::up_add_archives,
            upload::up_nzb,
            requests::rq_me,
            requests::rq_list,
            requests::rq_set_status
        ])
        .run(tauri::generate_context!())
        .expect("error while running reborn");
}
