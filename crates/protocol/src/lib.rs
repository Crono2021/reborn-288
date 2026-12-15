//! Worker ⇄ coordinator protocol (JSON over HTTPS, pull model).
//!
//! The worker always initiates (no inbound ports needed). The coordinator
//! sends **data only** — links to transfer and recommended limits — never
//! commands, file paths or credentials. All worker endpoints authenticate
//! with `Authorization: Bearer <worker token>`; assignment-scoped calls also
//! carry the assignment's lease token (fencing).
//!
//! | endpoint                          | purpose                                   |
//! |-----------------------------------|-------------------------------------------|
//! | `POST /api/v1/worker/register`    | enrollment token → worker id + token      |
//! | `POST /api/v1/worker/status`      | report availability without a job         |
//! | `POST /api/v1/worker/claim`       | ask for a job (may return none)           |
//! | `POST /api/v1/worker/check-duplicate` | check binary duplicates before upload |
//! | `POST /api/v1/worker/local-publication` | submit a local upload for verification |
//! | `POST /api/v1/worker/heartbeat`   | renew lease, report progress, learn cancel|
//! | `POST /api/v1/worker/complete`    | submit NZB + file hashes (idempotent)     |
//! | `POST /api/v1/worker/fail`        | report failure                            |
//! | `GET  /api/v1/worker/overview`    | aggregate network figures (no identities) |
//! | `POST /api/v1/worker/profile`     | the nick this worker shows to others      |
//! | `GET  /api/v1/worker/community`   | collaborators, ranking and catalog        |

use serde::{Deserialize, Serialize};

mod replica;
pub use replica::*;

pub const PROTOCOL_VERSION: u32 = 1;
pub const MAX_NZB_BYTES: usize = 64 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkerStatus {
    Available,
    Transferring,
    Resting,
    Paused,
    OutsideSchedule,
    QuotaReached,
    ProviderRestricted,
    /// Derived by the coordinator when a worker stops reporting.
    Disconnected,
}

impl WorkerStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            WorkerStatus::Available => "available",
            WorkerStatus::Transferring => "transferring",
            WorkerStatus::Resting => "resting",
            WorkerStatus::Paused => "paused",
            WorkerStatus::OutsideSchedule => "outside_schedule",
            WorkerStatus::QuotaReached => "quota_reached",
            WorkerStatus::ProviderRestricted => "provider_restricted",
            WorkerStatus::Disconnected => "disconnected",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RegisterRequest {
    pub protocol_version: u32,
    pub enrollment_token: String,
    pub worker_name: String,
    pub platform: String,
    pub app_version: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RegisterResponse {
    pub worker_id: String,
    /// Shown once; the coordinator only stores its hash.
    pub worker_token: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StatusRequest {
    pub status: WorkerStatus,
    #[serde(default)]
    pub detail: Option<String>,
}

/// Limits the coordinator *recommends*. Workers apply `min(local, recommended)`:
/// a recommendation can never raise a user's local limit.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecommendedLimits {
    pub max_download_bytes_per_sec: Option<u64>,
    pub max_upload_bytes_per_sec: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClaimRequest {
    pub protocol_version: u32,
    /// Worker can fetch NZB source URLs itself (currently nzbindex.com).
    /// Missing fields from older workers default to false.
    #[serde(default)]
    pub supports_nzb_source: bool,
    /// Worker can resolve hoster links (it has an AllDebrid account).
    /// Missing in older workers, which always could: defaults to true.
    #[serde(default = "yes")]
    pub supports_hoster_source: bool,
    /// Worker can use a fresh checkpoint for a replica repair.
    #[serde(default)]
    pub supports_replica_generation: bool,
    /// Worker asks to prepare a second assignment while it finishes the
    /// current one (at most one extra; never more than two active).
    /// Older coordinators ignore the field and answer Empty when busy.
    #[serde(default)]
    pub prefetch: bool,
    /// Anonymous fingerprint of the worker's hoster account (see
    /// [`FailRequest::source_account`]): links this account just reported
    /// down go to workers with other accounts first.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_account: Option<String>,
}

fn yes() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Assignment {
    pub job_id: String,
    pub assignment_id: String,
    /// Fencing token for this assignment only.
    pub lease_token: String,
    pub attempt: u32,
    pub link: String,
    pub assigned_at: i64,
    pub lease_expires_at: i64,
    pub heartbeat_interval_secs: u64,
    /// A replica loss requires a fresh publication, including on the prior worker.
    #[serde(default)]
    pub replica_generation: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClaimResponse {
    pub assignment: Option<Assignment>,
    pub recommended_limits: RecommendedLimits,
    /// When no job is available: suggested wait before asking again.
    pub retry_after_secs: u64,
    /// Coordinator accepts PAR 2.0 companion `.par2` / `.vol*.par2` entries in
    /// `CompleteRequest::nzb_xml`. Missing from older coordinators: defaults to false.
    #[serde(default)]
    pub accepts_par2_companions: bool,
    /// True when the worker's app version is below the coordinator's minimum
    /// required version, so no job was assigned until it updates.
    #[serde(default)]
    pub update_required: bool,
    /// Minimum worker version required by the coordinator, when enforced.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_worker_version: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProgressReport {
    pub bytes_total: u64,
    pub bytes_confirmed: u64,
    pub bytes_downloaded: u64,
    pub bytes_uploaded: u64,
    pub segments_total: u64,
    pub segments_confirmed: u64,
}

/// Metadata the worker learns after resolving the link (no secrets, no
/// download URLs): lets the coordinator detect already-published content.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ResolvedInfo {
    /// e.g. `btih:<hex>` for magnets. Not a file hash.
    pub source_id: Option<String>,
    pub files: Vec<ResolvedFile>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ResolvedFile {
    pub name: String,
    pub size: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DuplicateCheckFile {
    pub size: u64,
    /// Present in phase 2 (after `NeedSamples`): lowercase hex SHA-256 over
    /// `(file_size, head 64 KiB, mid 64 KiB, tail 64 KiB)`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sample_hash: Option<String>,
}

/// `POST /api/v1/worker/check-duplicate`: two-phase pre-upload duplicate check.
///
/// Phase 1 sends sizes only (zero source bytes read). Only if every file's size
/// matches a healthy catalog entry does the coordinator ask for `NeedSamples`,
/// and phase 2 sends the 192 KiB `sample_hash` per file.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DuplicateCheckRequest {
    pub assignment_id: String,
    pub lease_token: String,
    pub files: Vec<DuplicateCheckFile>,
}

/// Read-only duplicate check for a local upload, without an assignment.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LocalDuplicateCheckRequest {
    pub scope: LocalDuplicateScope,
    pub files: Vec<DuplicateCheckFile>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LocalDuplicateScope {
    Local,
}

/// The existing assignment request retains its wire representation.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum DuplicateCheckQuery {
    Assignment(DuplicateCheckRequest),
    Local(LocalDuplicateCheckRequest),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DuplicateStatus {
    /// No healthy catalog entry matches: proceed with upload.
    Unique,
    /// Size candidates exist: compute `sample_hash` and re-check.
    NeedSamples,
    /// Exact binary match found. For an assignment the job is marked `reused`.
    Reused,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DuplicateCheckResponse {
    pub status: DuplicateStatus,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HeartbeatRequest {
    pub assignment_id: String,
    pub lease_token: String,
    pub progress: ProgressReport,
    #[serde(default)]
    pub resolved: Option<ResolvedInfo>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopReason {
    CancelledByAdmin,
    LeaseLost,
    /// Content already available (catalog match); no need to publish.
    AlreadyAvailable,
    QueuePaused,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HeartbeatResponse {
    pub lease_expires_at: i64,
    /// When set, the worker must stop posting immediately.
    pub stop: Option<StopReason>,
}

/// Aggregate figures a worker may see about the coordinator's network.
/// Never contains other workers' names, links or identities.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetworkOverview {
    /// Links waiting in the queue (pending or retrying).
    pub jobs_pending: u64,
    /// Links being transferred right now.
    pub jobs_active: u64,
    /// Collaborators seen recently (not revoked).
    pub workers_active: u64,
    /// Files published by the whole network since 00:00 UTC.
    pub files_published_today: u64,
    pub bytes_published_today: u64,
    /// Newest worker version the administrator recommends, if known.
    pub latest_worker_version: Option<String>,
    /// Minimum worker version required to receive new jobs, if configured.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_worker_version: Option<String>,
}

/// Longest nick accepted, in characters (Telegram usernames are ≤ 32).
pub const MAX_NICK_CHARS: usize = 32;

/// Why a nick was rejected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NickError {
    TooLong,
    InvalidChar,
}

impl std::fmt::Display for NickError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            NickError::TooLong => write!(f, "the nick is longer than {MAX_NICK_CHARS} characters"),
            NickError::InvalidChar => {
                f.write_str("the nick may only contain letters, digits, '_', '.' and '-'")
            }
        }
    }
}

impl std::error::Error for NickError {}

/// Normalizes a nick typed by a user: surrounding spaces and one leading `@`
/// are dropped (people paste their Telegram handle). Empty means "no nick"
/// (`Ok(None)`). Only letters, digits, `_`, `.` and `-` are allowed, so a
/// nick is always a single safe word wherever it is shown.
pub fn normalize_nick(s: &str) -> Result<Option<String>, NickError> {
    let s = s.trim();
    let s = s.strip_prefix('@').unwrap_or(s);
    if s.is_empty() {
        return Ok(None);
    }
    if s.chars().count() > MAX_NICK_CHARS {
        return Err(NickError::TooLong);
    }
    if !s
        .chars()
        .all(|c| c.is_alphanumeric() || matches!(c, '_' | '.' | '-'))
    {
        return Err(NickError::InvalidChar);
    }
    Ok(Some(s.to_string()))
}

/// `POST /profile`: the nick this worker shows to other collaborators.
/// `None` (or empty) = no nick: the worker appears as anonymous.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfileRequest {
    #[serde(default)]
    pub nick: Option<String>,
}

/// `GET /community`: what collaborators share with each other, shown on the
/// app's Home. The administrator can switch it off (`enabled: false`, every
/// list empty). Nicks are chosen by each collaborator (anything, possibly
/// invented) and are the only identity shown: never worker names, ids,
/// links or accounts. Workers without a nick appear as anonymous (`nick:
/// None`); in the ranking they are grouped into a single entry.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CommunityOverview {
    pub enabled: bool,
    /// Unix time the figures were computed (they are cached for a few seconds).
    pub generated_at: i64,
    /// Upload speed of the whole network right now (sum of active uploads).
    pub upload_bytes_per_sec: u64,
    /// Bytes uploaded by every collaborator since the coordinator started.
    pub total_bytes_uploaded: u64,
    /// Jobs (films or episodes) completed by every collaborator.
    pub total_jobs_completed: u64,
    pub catalog: CatalogProgress,
    /// How many collaborators are connected (`online` lists the first ones).
    pub online_count: u64,
    /// Collaborators connected right now, uploading ones first.
    pub online: Vec<OnlineCollaborator>,
    /// By bytes uploaded, highest first. When the requesting collaborator is
    /// not among the first entries, its own entry is appended at the end.
    pub ranking: Vec<RankingEntry>,
    /// Latest completed jobs, newest first.
    pub recent: Vec<RecentUpload>,
}

/// Jobs by stage (failed and cancelled jobs are not counted).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CatalogProgress {
    /// Published, or found already published.
    pub done: u64,
    /// Being transferred now.
    pub active: u64,
    /// Waiting in the queue.
    pub pending: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OnlineCollaborator {
    /// `None` = no nick (anonymous).
    pub nick: Option<String>,
    /// The collaborator making the request (any of its computers).
    pub you: bool,
    /// [`WorkerStatus`] as text (`available`, `resting`…; text so a newer
    /// status never breaks an older app).
    pub status: String,
    /// Sum over this collaborator's computers.
    pub upload_bytes_per_sec: u64,
    pub uploads: Vec<ActiveUpload>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveUpload {
    /// Main file name, once the worker has resolved the link.
    pub title: Option<String>,
    pub bytes_total: u64,
    pub bytes_confirmed: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RankingEntry {
    /// 1 = first.
    pub position: u64,
    /// `None` = every collaborator without a nick, grouped.
    pub nick: Option<String>,
    pub you: bool,
    pub bytes_uploaded: u64,
    pub jobs_completed: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecentUpload {
    pub title: Option<String>,
    /// Who uploaded it (`None` = anonymous).
    pub nick: Option<String>,
    pub completed_at: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct AudioStreamInfo {
    pub codec: String,
    pub channels: i64,
    pub language: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct SubtitleStreamInfo {
    pub language: String,
    pub forced: bool,
}

/// Technical container header metadata extracted in streaming by the worker
/// (before container sanitization) and sent privately to the coordinator.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct FileMediaInfo {
    pub width: i64,
    pub height: i64,
    pub video_codec: String,
    #[serde(default)]
    pub hdr_format: String,
    #[serde(default)]
    pub audio: Vec<AudioStreamInfo>,
    #[serde(default)]
    pub subtitles: Vec<SubtitleStreamInfo>,
    #[serde(default)]
    pub duration_secs: Option<u64>,
    #[serde(default)]
    pub container_title: String,
    #[serde(default)]
    pub container_ext: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CompletedFile {
    pub original_name: String,
    pub publish_name: String,
    pub size: u64,
    pub sha256: String,
    /// Fast 3-window content fingerprint (head/mid/tail 64 KiB + size) for
    /// pre-upload binary deduplication across different links/providers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sample_hash: Option<String>,
    /// Optional logical folder components (e.g. `["Dark (2017)", "Temporada 2"]`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub original_path: Vec<String>,
    /// Optional technical container metadata probed while streaming.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media_info: Option<FileMediaInfo>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompleteRequest {
    pub assignment_id: String,
    pub lease_token: String,
    pub nzb_xml: String,
    pub files: Vec<CompletedFile>,
    pub source_id: Option<String>,
    pub bytes_downloaded: u64,
    pub bytes_uploaded: u64,
    /// Legacy worker telemetry. Accepted for wire compatibility and ignored.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verification: Option<UploadVerification>,
}

/// An authenticated worker's local upload. Replays of the same manifest job
/// ID by the same worker are idempotent. Local paths are never included.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LocalPublicationRequest {
    pub title: String,
    pub metadata: Option<LocalMediaMetadata>,
    pub nzb_xml: String,
    pub manifest: LocalPublicationManifest,
    pub confidence: LocalPublicationConfidence,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LocalPublicationConfidence {
    Unverified,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalMediaMetadata {
    pub kind: LocalMediaKind,
    pub tmdb_id: Option<u64>,
    pub tvdb_id: Option<u64>,
    pub season: Option<u32>,
    pub episodes: Vec<u32>,
    /// Audio languages (ISO 639-2, e.g. `spa`) as the uploader confirmed
    /// them; «Subir» does not upload without them. Older coordinators ignore
    /// it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub audio_languages: Vec<String>,
    /// Quality label shown in the upload's name, e.g. `1080p` or `4k`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quality: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LocalMediaKind {
    Movie,
    Tv,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LocalPublicationManifest {
    pub format: String,
    pub job_id: String,
    pub created_at: i64,
    pub files: Vec<LocalPublicationFile>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LocalPublicationFile {
    pub publish_name: String,
    pub original_name: String,
    pub path: Vec<String>,
    pub size: u64,
    pub sha256: String,
    /// Input byte fingerprint, if the worker has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sample_hash: Option<String>,
    /// Technical details read from the file while it was uploaded, as for
    /// [`CompletedFile`]. Older coordinators ignore it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media_info: Option<FileMediaInfo>,
}

/// What a worker checked after posting a job (pipelined `STAT` of every
/// article on its download account). Missing articles are reposted before
/// completing, so a completed job reports what could not be confirmed yet.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct UploadVerification {
    /// Articles checked (data and PAR2).
    pub checked: u64,
    /// Present on the server they were posted to but not yet visible on the
    /// download account (propagation between backbones still running).
    pub not_propagated: u64,
    /// The download account is a different server from the upload one, so
    /// the check also proves propagation.
    pub cross_server: bool,
    /// Time the job waited for the check once posting ended, in
    /// milliseconds (most of the check runs while posting).
    pub elapsed_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FailRequest {
    pub assignment_id: String,
    pub lease_token: String,
    /// Redacted, human-readable reason.
    pub error: String,
    pub retryable: bool,
    /// When `retryable` and set: delay before the coordinator hands this job
    /// out again (e.g. a hoster link confirmed down now may return later).
    /// Absent on old workers; coordinators ignore it otherwise and clamp it
    /// to a sane maximum.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_after_secs: Option<u64>,
    /// Anonymous fingerprint of the hoster account that saw the failure (a
    /// truncated hash of the AllDebrid key, never the key). A link reported
    /// down is re-checked by a different account before it is given up.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_account: Option<String>,
    /// The assignment was never started (a prepared job handed back on
    /// shutdown/pause): requeue it without spending an attempt. Older
    /// coordinators ignore the flag and treat it as a retryable failure.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub release: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApiErrorBody {
    pub error: String,
    pub code: String,
}

/// Parses `MAJOR.MINOR.PATCH` (an optional leading `v` and any `-suffix` are
/// ignored). `None` if it is not a plain version.
pub fn parse_version(v: &str) -> Option<(u64, u64, u64)> {
    let v = v.trim().trim_start_matches('v');
    let core = v.split(['-', '+']).next()?;
    let mut it = core.split('.').map(|p| p.parse::<u64>().ok());
    let r = (it.next()??, it.next()??, it.next()??);
    it.next().is_none().then_some(r)
}

/// True when `candidate` is a strictly newer version than `current`.
pub fn is_newer_version(candidate: &str, current: &str) -> bool {
    matches!((parse_version(candidate), parse_version(current)), (Some(a), Some(b)) if a > b)
}

/// True when `current` is a valid semver version greater than or equal to
/// `minimum`. Unparseable `current` versions do not meet a valid `minimum`.
pub fn version_meets_minimum(current: &str, minimum: &str) -> bool {
    matches!((parse_version(current), parse_version(minimum)), (Some(cur), Some(min)) if cur >= min)
}

#[cfg(test)]
mod version_tests {
    use super::*;

    #[test]
    fn normalizes_nicks() {
        assert_eq!(normalize_nick("  @Zeta_88 "), Ok(Some("Zeta_88".into())));
        assert_eq!(normalize_nick("josé.m-1"), Ok(Some("josé.m-1".into())));
        assert_eq!(normalize_nick(""), Ok(None));
        assert_eq!(normalize_nick("  @ "), Ok(None));
        assert_eq!(normalize_nick("a b"), Err(NickError::InvalidChar));
        assert_eq!(normalize_nick("<b>"), Err(NickError::InvalidChar));
        assert_eq!(normalize_nick("@@x"), Err(NickError::InvalidChar));
        assert_eq!(normalize_nick("a\u{202e}b"), Err(NickError::InvalidChar));
        assert_eq!(normalize_nick(&"ñ".repeat(32)), Ok(Some("ñ".repeat(32))));
        assert_eq!(normalize_nick(&"x".repeat(33)), Err(NickError::TooLong));
    }

    #[test]
    fn community_overview_tolerates_missing_fields() {
        // An older or newer coordinator may send fewer or more fields.
        let c: CommunityOverview =
            serde_json::from_str(r#"{"enabled":true,"extra":1,"catalog":{"done":2}}"#).unwrap();
        assert!(c.enabled);
        assert_eq!(c.catalog.done, 2);
        assert!(c.online.is_empty());
    }

    #[test]
    fn claim_request_prefetch_defaults_for_old_workers() {
        // An old worker never sends `prefetch`: it must deserialize as false.
        let r: ClaimRequest =
            serde_json::from_str(r#"{"protocol_version":1,"supports_hoster_source":true}"#)
                .unwrap();
        assert!(!r.prefetch);
        assert!(!r.supports_nzb_source);
        // A newer coordinator ignores the extra field when replying.
        let json = serde_json::to_string(&ClaimRequest {
            protocol_version: 1,
            supports_nzb_source: false,
            supports_hoster_source: true,
            supports_replica_generation: true,
            prefetch: true,
            source_account: None,
        })
        .unwrap();
        assert!(json.contains("\"prefetch\":true"));
    }

    #[test]
    fn compares_versions() {
        assert_eq!(parse_version("v0.1.10"), Some((0, 1, 10)));
        assert_eq!(parse_version("1.2"), None);
        assert_eq!(parse_version("1.2.3.4"), None);
        assert!(is_newer_version("0.1.10", "0.1.9"));
        assert!(!is_newer_version("0.1.1", "0.1.1"));
        assert!(!is_newer_version("garbage", "0.1.0"));
        assert!(version_meets_minimum("0.1.16", "0.1.15"));
        assert!(version_meets_minimum("0.1.15", "0.1.15"));
        assert!(!version_meets_minimum("0.1.14", "0.1.15"));
        assert!(!version_meets_minimum("0", "0.1.15"));
        assert!(!version_meets_minimum("garbage", "0.1.15"));
    }
}
