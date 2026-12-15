//! The request site (`reborn-requests`): uploaders see what people asked for,
//! take a request («En curso») or let it go, and every finished upload is
//! reported so the requests it answers close by themselves.
//!
//! The site is a separate service. It signs uploaders in with their Reborn
//! worker token (it keeps a copy of the coordinator's token hashes and nicks),
//! so only joined workers with a nick can use it. It is a third-party URL for
//! this computer: every call goes through [`reborn_providers::net_guard`].

use crate::config::WorkerConfig;
use crate::runner::WorkerContext;
use crate::secrets::names;
use reborn_core::Secret;
use reborn_protocol::{LocalMediaKind, LocalMediaMetadata};
use reborn_providers::net_guard::{self, NetPolicy};
use serde::{Deserialize, Serialize};
use std::time::Duration;
use url::Url;

/// Where the request site lives unless the config says otherwise.
pub const DEFAULT_REQUESTS_URL: &str = "https://peticiones.reborn.dns.army";

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum RequestsError {
    /// Not joined to a coordinator, or no worker token on this computer.
    #[error("requests_not_joined")]
    NotJoined,
    /// The site does not know this worker (no nick yet, revoked, or not
    /// copied yet: it copies the workers every few minutes).
    #[error("requests_unauthorized")]
    Unauthorized,
    /// Someone else has it «En curso».
    #[error("requests_taken")]
    Taken,
    #[error("requests_forbidden")]
    Forbidden,
    #[error("requests_not_found")]
    NotFound,
    #[error("requests_rate_limited")]
    RateLimited,
    #[error("requests_bad_url")]
    BadUrl,
    #[error("requests_unavailable: {0}")]
    Http(String),
}

/// Who the site says we are.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RequestsMe {
    pub label: String,
    #[serde(default)]
    pub uploader: bool,
}

/// One request, as the site lists it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RequestItem {
    pub id: u64,
    /// `movie` or `series`.
    #[serde(rename = "type")]
    pub kind: String,
    pub tmdb_id: u64,
    /// `None` = the whole series (or a film).
    pub season: Option<u32>,
    /// `None` = the whole season.
    pub episode: Option<u32>,
    /// `pending`, `approved`, `in_progress`, `rejected` or `done`.
    pub status: String,
    pub votes: i64,
    pub title: Option<String>,
    pub year: Option<i32>,
    pub poster: Option<String>,
    pub note: Option<String>,
    /// Who has it (nick or collaborator label).
    pub handled_by: Option<String>,
    /// Imported from a catalog («Moria»), or `None` when asked on the site.
    pub source: Option<String>,
    /// Ours («En curso» by this worker).
    #[serde(default)]
    pub mine: bool,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RequestPage {
    pub total: u64,
    pub items: Vec<RequestItem>,
}

/// What to list. Everything empty = open requests, most voted first.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct RequestQuery {
    /// `open` (default), `in_progress`, `done` or `rejected`.
    #[serde(default)]
    pub status: Option<String>,
    /// `movie` or `series`.
    #[serde(default)]
    pub kind: Option<String>,
    /// Title contains this.
    #[serde(default)]
    pub q: Option<String>,
    /// Only these TMDB ids (at most 200).
    #[serde(default)]
    pub tmdb: Vec<u64>,
    #[serde(default)]
    pub offset: u64,
}

/// A finished upload, as the site wants it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct UploadReport {
    #[serde(rename = "type")]
    pub kind: &'static str,
    pub tmdb_id: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub season: Option<u32>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub episodes: Vec<u32>,
}

impl UploadReport {
    /// The report for an upload identified as `m`; `None` without a TMDB id
    /// or (for a series) without a season.
    pub fn from_metadata(m: &LocalMediaMetadata) -> Option<Self> {
        let tmdb_id = m.tmdb_id.filter(|&id| id > 0)?;
        Some(match m.kind {
            LocalMediaKind::Movie => Self {
                kind: "movie",
                tmdb_id,
                season: None,
                episodes: Vec::new(),
            },
            LocalMediaKind::Tv => Self {
                kind: "series",
                tmdb_id,
                season: Some(m.season?),
                episodes: m.episodes.clone(),
            },
        })
    }
}

/// What the site did with a report.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct UploadOutcome {
    /// Requests closed («Hecha»).
    pub closed: Vec<u64>,
    /// Requests now «En curso» with us (a season or series still incomplete).
    pub taken: Vec<u64>,
}

/// The request site's URL for `config` (the default when not set).
pub fn requests_url(config: &WorkerConfig) -> &str {
    config
        .requests_url
        .as_deref()
        .map(str::trim)
        .filter(|u| !u.is_empty())
        .unwrap_or(DEFAULT_REQUESTS_URL)
}

pub struct RequestsClient {
    http: reqwest::Client,
    base: Url,
    token: Secret,
}

impl RequestsClient {
    pub fn new(base: &str, token: Secret, policy: NetPolicy) -> Result<Self, RequestsError> {
        let mut base = Url::parse(base.trim()).map_err(|_| RequestsError::BadUrl)?;
        net_guard::check_url(&base, policy).map_err(|_| RequestsError::BadUrl)?;
        if !base.path().ends_with('/') {
            let p = format!("{}/", base.path());
            base.set_path(&p);
        }
        let http = net_guard::guarded_client(policy, reborn_providers::http::USER_AGENT)
            .map_err(|e| RequestsError::Http(reborn_core::redact(&e.to_string())))?;
        Ok(Self { http, base, token })
    }

    /// The client for this worker: its request site and its coordinator token.
    pub fn for_context(ctx: &WorkerContext) -> Result<Self, RequestsError> {
        let c = &ctx.config.coordinator;
        if !c.enabled || c.url.is_none() {
            return Err(RequestsError::NotJoined);
        }
        let token = ctx
            .secrets
            .get(names::COORDINATOR_TOKEN)
            .ok()
            .flatten()
            .ok_or(RequestsError::NotJoined)?;
        let url = requests_url(&ctx.config);
        // A site on this computer (tests, a local copy) may be plain http.
        let local = Url::parse(url)
            .ok()
            .and_then(|u| {
                u.host_str()
                    .map(|h| matches!(h, "localhost" | "127.0.0.1" | "[::1]"))
            })
            .unwrap_or(false);
        let policy = if local {
            NetPolicy::LOCAL_TESTING
        } else {
            NetPolicy::STRICT
        };
        Self::new(url, token, policy)
    }

    fn url(&self, path: &str) -> Result<Url, RequestsError> {
        self.base.join(path).map_err(|_| RequestsError::BadUrl)
    }

    async fn send<R: serde::de::DeserializeOwned>(
        &self,
        req: reqwest::RequestBuilder,
    ) -> Result<Option<R>, RequestsError> {
        let r = req
            .bearer_auth(self.token.expose())
            .timeout(Duration::from_secs(30))
            .send()
            .await
            .map_err(|e| RequestsError::Http(reborn_core::redact(&e.without_url().to_string())))?;
        match r.status().as_u16() {
            200 | 201 => r
                .json()
                .await
                .map(Some)
                .map_err(|_| RequestsError::Http("invalid answer".into())),
            204 => Ok(None),
            401 => Err(RequestsError::Unauthorized),
            403 => Err(RequestsError::Forbidden),
            404 => Err(RequestsError::NotFound),
            409 => Err(RequestsError::Taken),
            429 => Err(RequestsError::RateLimited),
            s => Err(RequestsError::Http(format!("HTTP {s}"))),
        }
    }

    pub async fn me(&self) -> Result<RequestsMe, RequestsError> {
        let req = self.http.get(self.url("api/me")?);
        self.send(req)
            .await?
            .ok_or_else(|| RequestsError::Http("empty answer".into()))
    }

    pub async fn list(&self, q: &RequestQuery) -> Result<RequestPage, RequestsError> {
        let mut url = self.url("api/requests")?;
        {
            let mut p = url.query_pairs_mut();
            p.append_pair("status", q.status.as_deref().unwrap_or("open"));
            if let Some(k) = q
                .kind
                .as_deref()
                .filter(|k| matches!(*k, "movie" | "series"))
            {
                p.append_pair("type", k);
            }
            if let Some(text) = q.q.as_deref().map(str::trim).filter(|t| !t.is_empty()) {
                p.append_pair("q", text);
            }
            if !q.tmdb.is_empty() {
                let ids: Vec<String> = q.tmdb.iter().take(200).map(u64::to_string).collect();
                p.append_pair("tmdb", &ids.join(","));
            }
            if q.offset > 0 {
                p.append_pair("offset", &q.offset.to_string());
            }
        }
        self.send(self.http.get(url))
            .await?
            .ok_or_else(|| RequestsError::Http("empty answer".into()))
    }

    /// `in_progress` (take it), `approved` (let it go) or `done`.
    pub async fn set_status(&self, id: u64, status: &str) -> Result<(), RequestsError> {
        let req = self
            .http
            .post(self.url(&format!("api/requests/{id}/status"))?)
            .json(&serde_json::json!({ "status": status }));
        self.send::<serde_json::Value>(req).await.map(|_| ())
    }

    pub async fn report_upload(&self, r: &UploadReport) -> Result<UploadOutcome, RequestsError> {
        let req = self.http.post(self.url("api/uploads")?).json(r);
        Ok(self.send(req).await?.unwrap_or_default())
    }
}

/// Tells the request site, in the background, that an upload identified as
/// `metadata` is now in Reborn. Failures are only logged: the site also checks
/// its «En curso» requests against Reborn by itself.
pub fn report_in_background(ctx: &WorkerContext, metadata: &LocalMediaMetadata) {
    let Some(report) = UploadReport::from_metadata(metadata) else {
        return;
    };
    let client = match RequestsClient::for_context(ctx) {
        Ok(c) => c,
        Err(e) => {
            tracing::debug!(error = %e, "upload not reported to the request site");
            return;
        }
    };
    tokio::spawn(async move {
        match client.report_upload(&report).await {
            Ok(o) => tracing::info!(
                closed = o.closed.len(),
                taken = o.taken.len(),
                "upload reported to the request site"
            ),
            Err(e) => tracing::warn!(error = %e, "could not report the upload to the request site"),
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn meta(
        kind: LocalMediaKind,
        tmdb: Option<u64>,
        season: Option<u32>,
        eps: &[u32],
    ) -> LocalMediaMetadata {
        LocalMediaMetadata {
            kind,
            tmdb_id: tmdb,
            tvdb_id: None,
            season,
            episodes: eps.to_vec(),
            audio_languages: vec!["spa".into()],
            quality: None,
        }
    }

    #[test]
    fn reports_only_identified_uploads() {
        assert_eq!(
            UploadReport::from_metadata(&meta(LocalMediaKind::Movie, Some(78), None, &[])),
            Some(UploadReport {
                kind: "movie",
                tmdb_id: 78,
                season: None,
                episodes: vec![]
            })
        );
        assert_eq!(
            UploadReport::from_metadata(&meta(LocalMediaKind::Tv, Some(1399), Some(2), &[5, 6])),
            Some(UploadReport {
                kind: "series",
                tmdb_id: 1399,
                season: Some(2),
                episodes: vec![5, 6]
            })
        );
        assert_eq!(
            UploadReport::from_metadata(&meta(LocalMediaKind::Movie, None, None, &[])),
            None
        );
        assert_eq!(
            UploadReport::from_metadata(&meta(LocalMediaKind::Tv, Some(1), None, &[1])),
            None
        );
        let json = serde_json::to_value(
            UploadReport::from_metadata(&meta(LocalMediaKind::Movie, Some(78), None, &[])).unwrap(),
        )
        .unwrap();
        assert_eq!(json, serde_json::json!({ "type": "movie", "tmdb_id": 78 }));
    }

    #[test]
    fn rejects_insecure_urls() {
        let t = || Secret::new("a".repeat(64));
        assert!(RequestsClient::new("http://peticiones.example", t(), NetPolicy::STRICT).is_err());
        assert!(RequestsClient::new("https://127.0.0.1", t(), NetPolicy::STRICT).is_err());
        assert!(
            RequestsClient::new("https://user:pw@peticiones.example", t(), NetPolicy::STRICT)
                .is_err()
        );
        assert!(RequestsClient::new("https://peticiones.example", t(), NetPolicy::STRICT).is_ok());
    }
}
