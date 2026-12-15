//! HTTP origin serving synthetic files (the role AllDebrid download hosts
//! play in production).

use crate::synthetic;
use axum::Router;
use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use bytes::Bytes;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

#[derive(Debug, Clone)]
pub struct FileSpec {
    pub size: u64,
    pub seed: u64,
    pub range_support: bool,
    /// Advertise byte ranges even if requests are ignored.
    pub advertise_ranges: bool,
    /// Explicitly reject Range instead of ignoring it when unsupported.
    pub reject_ranges: bool,
    pub etag: Option<String>,
    /// Abort the response body after this many bytes, for the next N requests.
    pub fail_after_bytes: Option<u64>,
    pub failures_remaining: u32,
    /// Approximate per-response throttle in bytes/second (0 = none).
    pub throttle_bps: u64,
    /// `Content-Disposition` header value to send, if any.
    pub content_disposition: Option<String>,
    /// Media type advertised by the origin.
    pub content_type: &'static str,
    /// Require this exact `User-Agent` when serving the file.
    pub expected_user_agent: Option<&'static str>,
    data: Option<Bytes>,
}

impl FileSpec {
    pub fn new(size: u64, seed: u64) -> Self {
        Self {
            size,
            seed,
            range_support: true,
            advertise_ranges: false,
            reject_ranges: false,
            etag: Some(format!("\"{seed:x}-{size:x}\"")),
            fail_after_bytes: None,
            failures_remaining: 0,
            throttle_bps: 0,
            content_disposition: None,
            content_type: "application/octet-stream",
            expected_user_agent: None,
            data: None,
        }
    }

    /// Serve an in-memory fixture, with the same range handling as a synthetic file.
    pub fn from_bytes(data: impl Into<Bytes>) -> Self {
        let data = data.into();
        let size = data.len() as u64;
        Self {
            etag: None,
            data: Some(data),
            ..Self::new(size, 0)
        }
    }
}

#[derive(Default)]
pub struct OriginState {
    pub files: Mutex<HashMap<String, FileSpec>>,
    pub requests: AtomicU64,
    pub range_requests: AtomicU64,
    pub bytes_served: AtomicU64,
}

pub struct HttpOrigin {
    pub addr: SocketAddr,
    pub state: Arc<OriginState>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for HttpOrigin {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl HttpOrigin {
    pub async fn start() -> HttpOrigin {
        let state = Arc::new(OriginState::default());
        let app = Router::new()
            .route("/files/{name}", get(serve))
            .with_state(Arc::clone(&state));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        HttpOrigin { addr, state, task }
    }

    pub fn add(&self, name: &str, spec: FileSpec) -> String {
        self.state
            .files
            .lock()
            .unwrap()
            .insert(name.to_string(), spec);
        self.url(name)
    }

    pub fn update(&self, name: &str, f: impl FnOnce(&mut FileSpec)) {
        if let Some(s) = self.state.files.lock().unwrap().get_mut(name) {
            f(s);
        }
    }

    pub fn url(&self, name: &str) -> String {
        format!("http://{}/files/{name}", self.addr)
    }
}

fn parse_range(h: &HeaderMap, size: u64) -> Option<(u64, u64)> {
    let v = h.get(header::RANGE)?.to_str().ok()?;
    let spec = v.strip_prefix("bytes=")?;
    let (a, b) = spec.split_once('-')?;
    let start: u64 = a.parse().ok()?;
    let end: u64 = if b.is_empty() {
        size.checked_sub(1)?
    } else {
        b.parse::<u64>().ok()?.min(size - 1)
    };
    (start <= end && end < size).then_some((start, end))
}

async fn serve(
    State(st): State<Arc<OriginState>>,
    Path(name): Path<String>,
    headers: HeaderMap,
) -> Response {
    st.requests.fetch_add(1, Ordering::Relaxed);
    let spec = {
        let mut files = st.files.lock().unwrap();
        let Some(spec) = files.get_mut(&name) else {
            return StatusCode::NOT_FOUND.into_response();
        };
        let snapshot = spec.clone();
        if spec.failures_remaining > 0 {
            spec.failures_remaining -= 1;
        }
        snapshot
    };
    if let Some(expected) = spec.expected_user_agent
        && headers
            .get(header::USER_AGENT)
            .and_then(|v| v.to_str().ok())
            != Some(expected)
    {
        return (StatusCode::BAD_REQUEST, "unexpected User-Agent").into_response();
    }
    let (status, start, end) = match (spec.range_support, parse_range(&headers, spec.size)) {
        (true, Some((s, e))) => {
            st.range_requests.fetch_add(1, Ordering::Relaxed);
            (StatusCode::PARTIAL_CONTENT, s, e + 1)
        }
        (true, None) | (false, _)
            if headers.contains_key(header::RANGE)
                && (spec.range_support || spec.reject_ranges) =>
        {
            return (
                StatusCode::RANGE_NOT_SATISFIABLE,
                [(header::CONTENT_RANGE, format!("bytes */{}", spec.size))],
            )
                .into_response();
        }
        _ => (StatusCode::OK, 0, spec.size),
    };
    let fail_at = (spec.failures_remaining > 0)
        .then_some(spec.fail_after_bytes)
        .flatten();
    let st2 = Arc::clone(&st);
    let (seed, throttle_bps, data) = (spec.seed, spec.throttle_bps, spec.data);
    let stream = futures::stream::unfold(start, move |pos| {
        let st = Arc::clone(&st2);
        let data = data.clone();
        async move {
            if pos >= end {
                return None;
            }
            if let Some(f) = fail_at
                && pos >= start + f
            {
                return Some((Err(std::io::Error::other("injected disconnect")), end));
            }
            let mut n = ((end - pos) as usize).min(64 * 1024);
            if let Some(f) = fail_at {
                n = n.min((start + f - pos) as usize).max(1);
            }
            if throttle_bps > 0 {
                tokio::time::sleep(std::time::Duration::from_secs_f64(
                    n as f64 / throttle_bps as f64,
                ))
                .await;
            }
            let chunk = match data {
                Some(data) => data.slice(pos as usize..pos as usize + n),
                None => Bytes::from(synthetic::bytes(seed, pos, n)),
            };
            st.bytes_served.fetch_add(n as u64, Ordering::Relaxed);
            Some((Ok::<Bytes, std::io::Error>(chunk), pos + n as u64))
        }
    });
    let mut resp = Response::new(Body::from_stream(stream));
    *resp.status_mut() = status;
    let h = resp.headers_mut();
    h.insert(header::CONTENT_LENGTH, HeaderValue::from(end - start));
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static(spec.content_type),
    );
    if spec.range_support || spec.advertise_ranges {
        h.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    }
    if status == StatusCode::PARTIAL_CONTENT {
        h.insert(
            header::CONTENT_RANGE,
            HeaderValue::from_str(&format!("bytes {}-{}/{}", start, end - 1, spec.size)).unwrap(),
        );
    }
    if let Some(e) = &spec.etag {
        h.insert(header::ETAG, HeaderValue::from_str(e).unwrap());
    }
    if let Some(cd) = &spec.content_disposition {
        h.insert(
            header::CONTENT_DISPOSITION,
            HeaderValue::from_str(cd).unwrap(),
        );
    }
    resp
}
