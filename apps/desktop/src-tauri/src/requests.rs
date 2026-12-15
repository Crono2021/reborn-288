//! «Peticiones» tab: what people asked for on the request site. Uploaders
//! take a request («En curso»), let it go or mark it done; finished uploads
//! are reported by the worker on their own.

use reborn_worker::requests::{RequestPage, RequestQuery, RequestsMe};
use reborn_worker::service::{LocalService, Res};
use std::sync::Arc;
use tauri::State;

#[tauri::command]
pub async fn rq_me(app: State<'_, Arc<LocalService>>) -> Res<RequestsMe> {
    app.requests_me().await
}

#[tauri::command]
pub async fn rq_list(app: State<'_, Arc<LocalService>>, query: RequestQuery) -> Res<RequestPage> {
    app.requests_list(query).await
}

/// `in_progress` (take it), `approved` (let it go) or `done`.
#[tauri::command]
pub async fn rq_set_status(app: State<'_, Arc<LocalService>>, id: u64, status: String) -> Res<()> {
    app.requests_set_status(id, &status).await
}
