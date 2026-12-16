//! Remote origins of the «Subir» tab: an AllDebrid link, an NZB file, or
//! archives on this computer.
//!
//! Volume sets (`.part01.rar`…, `.r00`…, `.001`…) are opened with
//! `reborn-rar`: each stored member (encrypted or not) becomes one more file
//! of the listing, read from its volumes on the fly.
//!
//! Their files are listed (container headers read in streaming, bounded
//! RAM, never written to disk) so the renamer can identify them, and later
//! streamed straight to Usenet like «Colaborar» jobs. Nothing is downloaded
//! to disk.

pub use crate::direct_download::{DirectDownloadControl, DirectDownloadProgress};
use crate::nzb_source::{NzbByteSource, NzbFetch};
use crate::runner::{WorkerContext, WorkerError};
use futures::future::BoxFuture;
use futures::{StreamExt, TryStreamExt, stream};
use reborn_media::MediaProbeInfo;
use reborn_media::probe::{self, StreamProbe};
use reborn_nntp::NntpConfig;
use reborn_nzb::Nzb;
use reborn_provider_alldebrid::AllDebridProvider;
use reborn_providers::{
    ByteSource, HttpByteSource, LocalFileSource, ResolvedLink, SourceError, SourceProvider,
};
use reborn_rar::{Archive, RarError, SetKind, Volume};
use serde::{Deserialize, Serialize};
use sha2::Digest;
use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

/// Bytes read from the start of a video to find its container headers.
const MAX_PROBE_BYTES: u64 = 16 * 1024 * 1024;
/// First range read for the container headers; later ones grow 4×.
const FIRST_PROBE_WINDOW: u64 = 1024 * 1024;
/// Start of an MP4 kept to read it with the end of the file (`moov` last).
const MP4_HEAD_BYTES: usize = 1024 * 1024;
/// End of an MP4 read when its `moov` box is not at the start.
const MP4_TAIL_BYTES: u64 = 8 * 1024 * 1024;
/// Time allowed to read the headers of one file.
const PROBE_TIMEOUT: Duration = Duration::from_secs(60);
/// Files listed from one link or NZB.
const MAX_REMOTE_FILES: usize = 1000;
/// Retries for listing (AllDebrid answers, Usenet articles).
const LIST_ATTEMPTS: u32 = 3;
/// Volumes of a set opened at once (one article or request each).
const VOLUME_OPENS: usize = 8;
/// Most volumes opened at once, whatever the account allows.
const MAX_VOLUME_OPENS: usize = 32;
/// Members of a set whose container headers are read at once.
const MEMBER_PROBES: usize = 4;
/// Files looked at under a folder for archives on this computer.
const MAX_DISK_FILES: usize = 5000;

/// Where the files of a remote «Subir» upload come from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RemoteOrigin {
    /// A hoster link or magnet unlocked with the AllDebrid account.
    AllDebrid { link: String },
    /// Multiple links unlocked as one logical archive source.
    AllDebridLinks { links: Vec<String> },
    /// Direct HTTP(S) sources are identified by a digest. Signed URLs never
    /// enter persisted jobs or statuses.
    Direct { digest: String },
    /// An NZB file on this computer, downloaded from the Usenet download
    /// account. `sha256` pins its content: a changed NZB is another job.
    Nzb { path: PathBuf, sha256: String },
    /// Archives (volume sets) under a folder of this computer. Their files
    /// are referenced by folders and name relative to `root`.
    Disk { root: PathBuf },
}

impl RemoteOrigin {
    /// Stable identity of the origin (job ids, de-duplication).
    pub fn key(&self) -> String {
        match self {
            Self::AllDebrid { link } => format!(
                "alldebrid:{}",
                reborn_provider_alldebrid::normalize_link(link)
                    .unwrap_or_else(|| link.trim().into())
            ),
            Self::AllDebridLinks { links } => {
                let mut links: Vec<_> = links
                    .iter()
                    .map(|l| {
                        reborn_provider_alldebrid::normalize_link(l)
                            .unwrap_or_else(|| l.trim().into())
                    })
                    .collect();
                links.sort();
                links.dedup();
                format!("alldebrid:{}", links.join("\n"))
            }
            Self::Direct { digest } => format!("direct:{digest}"),
            Self::Nzb { sha256, .. } => format!("nzb:{sha256}"),
            Self::Disk { root } => format!("disk:{}", root.display()),
        }
    }

    /// Origin shown as a badge in the UI.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::AllDebrid { .. } | Self::AllDebridLinks { .. } => "alldebrid",
            Self::Direct { .. } => "direct",
            Self::Nzb { .. } => "nzb",
            Self::Disk { .. } => "disk",
        }
    }

    fn is_nzb(&self) -> bool {
        matches!(self, Self::Nzb { .. })
    }
}

/// One file of a remote origin, as listed when it was added.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteFileRef {
    /// Position in the resolved link, direct URL list or NZB's `<file>`s.
    pub index: usize,
    /// Original name (untrusted text, never used as a local path).
    pub name: String,
    /// Folders inside the link (torrent folders), untrusted.
    #[serde(default)]
    pub path: Vec<String>,
    pub size: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_file_id: Option<String>,
    /// Set for a file inside an archive: then `index`, `name`, `path` and
    /// `size` describe the file inside, and the archive says where it is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archive: Option<Box<ArchiveRef>>,
}

/// Kind of a set of volumes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArchiveKind {
    Rar,
    Split,
    Zip,
}

impl From<ArchiveKind> for SetKind {
    fn from(k: ArchiveKind) -> Self {
        match k {
            ArchiveKind::Rar => SetKind::Rar,
            ArchiveKind::Split => SetKind::Split,
            ArchiveKind::Zip => SetKind::Zip,
        }
    }
}

/// Where a file inside an archive is: the volumes of its set, in order, and
/// its path inside (`/`-separated; for a plain split, the joined name).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArchiveRef {
    pub kind: ArchiveKind,
    pub volumes: Vec<RemoteFileRef>,
    pub member: String,
}

impl RemoteFileRef {
    /// `rar` or `split` for a file inside an archive.
    pub fn archive_kind(&self) -> Option<ArchiveKind> {
        self.archive.as_ref().map(|a| a.kind)
    }
}

/// A listed file with what could be read of it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RemoteListedFile {
    pub file: RemoteFileRef,
    /// A video container recognised from its first bytes (`mkv`, `mp4`…),
    /// for files whose name has no video extension (obfuscated).
    #[serde(default)]
    pub sniffed_ext: Option<String>,
    /// Container headers (resolution, codecs, tracks…), if readable.
    #[serde(default)]
    pub media: Option<MediaProbeInfo>,
}

/// What a link or NZB holds that «Subir» can use.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RemoteListing {
    pub origin: RemoteOrigin,
    /// Videos and subtitles.
    pub files: Vec<RemoteListedFile>,
    /// Archives left out: compressed, incomplete or of a kind that cannot
    /// be read (for example, `.7z` or a split ZIP).
    pub archives: usize,
    /// Encrypted archives left out because the password is missing or wrong.
    #[serde(default)]
    pub locked: usize,
    /// Files left out because they are not playable video nor subtitles
    /// (a disc image `.iso`, an unknown kind…): their names, at most
    /// [`MAX_SKIPPED_NAMES`]. Never lists the usual extras (`.nfo`, `.par2`…).
    #[serde(default)]
    pub skipped: Vec<String>,
    /// Incomplete archive sets, reported by display name only.
    #[serde(default)]
    pub incomplete: Vec<String>,
}

/// Names kept in [`RemoteListing::skipped`].
pub const MAX_SKIPPED_NAMES: usize = 10;
pub const MAX_INCOMPLETE_NAMES: usize = 10;

impl RemoteListing {
    fn skip(&mut self, name: &str) {
        if self.skipped.len() < MAX_SKIPPED_NAMES && !self.skipped.iter().any(|n| n == name) {
            self.skipped.push(name.to_string());
        }
    }

    fn incomplete(&mut self, name: &str) {
        if self.incomplete.len() < MAX_INCOMPLETE_NAMES
            && !self.incomplete.iter().any(|n| n == name)
        {
            self.incomplete.push(name.to_string());
        }
    }
}

const VIDEO_EXTENSIONS: &[&str] = &[
    "3gp", "avi", "divx", "flv", "m2ts", "m4v", "mk3d", "mkv", "mov", "mp4", "mpeg", "mpg", "mts",
    "ogm", "rmvb", "ts", "vob", "webm", "wmv", "xvid",
];
const SUBTITLE_EXTENSIONS: &[&str] = &["ass", "idx", "smi", "srt", "ssa", "sub", "sup", "vtt"];
/// Never media: not listed and, in an NZB, not even inspected.
const OTHER_EXTENSIONS: &[&str] = &[
    "bin", "bmp", "cfg", "db", "exe", "gif", "htm", "html", "ico", "ini", "jpeg", "jpg", "json",
    "log", "md", "md5", "nfo", "nzb", "par2", "pdf", "png", "sfv", "sha256", "txt", "url", "webp",
    "xml",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FileClass {
    Video,
    Subtitle,
    Archive,
    Other,
    /// No recognisable extension: an obfuscated name, maybe a video.
    Unknown,
}

fn classify(name: &str) -> FileClass {
    let lower = name.to_ascii_lowercase();
    let Some((stem, ext)) = lower.rsplit_once('.') else {
        return FileClass::Unknown;
    };
    let numeric = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    if VIDEO_EXTENSIONS.contains(&ext) {
        FileClass::Video
    } else if SUBTITLE_EXTENSIONS.contains(&ext) {
        FileClass::Subtitle
    } else if matches!(ext, "rar" | "7z" | "zip" | "tar" | "gz" | "xz" | "bz2")
        // .r00, .s01, .z01 volumes and plain .001 splits (`movie.mkv.001`)
        || (ext.len() == 3 && matches!(ext.as_bytes()[0], b'r' | b's' | b'z') && numeric(&ext[1..]))
        || (numeric(ext) && ext.len() <= 4 && stem.contains('.'))
    {
        FileClass::Archive
    } else if OTHER_EXTENSIONS.contains(&ext) {
        FileClass::Other
    } else {
        FileClass::Unknown
    }
}

/// A name the listing can hold: one plain component of reasonable length.
fn clean_name(name: &str) -> bool {
    !name.trim().is_empty()
        && name.len() <= 255
        && !name.contains(['/', '\\'])
        && name != "."
        && name != ".."
        && !name.chars().any(char::is_control)
}

/// Reads an NZB file from this computer (at most the import limit).
fn read_nzb(path: &Path) -> Result<(Nzb, String), WorkerError> {
    let invalid = |m: &str| WorkerError::Other(m.into());
    if !path.is_absolute() {
        return Err(invalid("nzb_invalid"));
    }
    let meta = std::fs::metadata(path)?;
    if !meta.is_file() || meta.len() > reborn_nzb::DEFAULT_MAX_NZB_BYTES as u64 {
        return Err(invalid("nzb_invalid"));
    }
    let bytes = std::fs::read(path)?;
    let sha256 = data_encoding::HEXLOWER.encode(&sha2::Sha256::digest(&bytes));
    let xml = reborn_nzb::decode_indexer_xml(bytes).map_err(|_| invalid("nzb_invalid"))?;
    let (nzb, _) = Nzb::parse_indexer(xml.as_bytes()).map_err(|_| invalid("nzb_invalid"))?;
    Ok((nzb, sha256))
}

/// Streams the start of `source` through [`StreamProbe`]; for an MP4 whose
/// `moov` box is at the end, reads the end too. Returns the sniffed container
/// extension and the headers, if found. Bounded RAM, nothing on disk.
pub async fn probe_source(
    source: &dyn ByteSource,
    size: u64,
    name: &str,
) -> (Option<String>, Option<MediaProbeInfo>) {
    tokio::time::timeout(PROBE_TIMEOUT, probe_inner(source, size, name))
        .await
        .unwrap_or((None, None))
}

async fn probe_inner(
    source: &dyn ByteSource,
    size: u64,
    name: &str,
) -> (Option<String>, Option<MediaProbeInfo>) {
    let basename = reborn_media::parse::strip_media_extension(name).to_string();
    let mut probe = StreamProbe::new(basename.clone());
    let cap = size.min(MAX_PROBE_BYTES);
    let mut head: Vec<u8> = Vec::new();
    let mut read = 0u64;
    // Growing windows: a range is often fetched whole (every NZB article
    // in it), and the headers usually fit in the first one.
    let mut window = FIRST_PROBE_WINDOW;
    while read < cap && !probe.is_done() {
        let end = (read + window).min(cap);
        let Ok(opened) = source.open_range(read, end).await else {
            break;
        };
        if opened.start_offset != read {
            break;
        }
        let mut stream = opened.stream;
        while let Some(Ok(chunk)) = stream.next().await {
            let take = (end - read).min(chunk.len() as u64) as usize;
            let chunk = &chunk[..take];
            if head.len() < MP4_HEAD_BYTES {
                let room = MP4_HEAD_BYTES - head.len();
                head.extend_from_slice(&chunk[..room.min(chunk.len())]);
            }
            probe.push(chunk);
            read += take as u64;
            if probe.is_done() || read >= end {
                break;
            }
        }
        if read < end {
            // done, or the stream ended early: nothing more to read
            break;
        }
        window = (window * 4).min(MAX_PROBE_BYTES);
    }
    let sniffed = probe::sniff_video_ext_bytes(&head[..head.len().min(64)]).map(str::to_string);
    let done = probe.is_done();
    let info = probe.finish();
    if info.is_some() || done || sniffed.as_deref() != Some("mp4") || size <= read {
        return (sniffed, info);
    }
    // MP4 with `moov` after `mdat`: read the end of the file and parse the
    // boxes over the two pieces.
    let tail_start = size.saturating_sub(MP4_TAIL_BYTES).max(head.len() as u64);
    let mut tail = Vec::new();
    if let Ok(opened) = source.open_range(tail_start, size).await
        && opened.start_offset == tail_start
    {
        let mut stream = opened.stream;
        while let Some(Ok(chunk)) = stream.next().await {
            tail.extend_from_slice(&chunk);
            if tail.len() as u64 >= size - tail_start {
                break;
            }
        }
    }
    tail.truncate((size - tail_start) as usize);
    let mut reader = Sparse {
        head,
        tail_start,
        tail,
        size,
        pos: 0,
    };
    let info = probe::mp4_snapshot(&mut reader).map(|snap| {
        let mut info = probe::gather(&snap, &basename, false, reborn_media::ProbeSource::Native);
        info.container_ext = "mp4".into();
        info
    });
    (sniffed, info)
}

/// The start and the end of a file, readable as one; reading the gap fails.
struct Sparse {
    head: Vec<u8>,
    tail_start: u64,
    tail: Vec<u8>,
    size: u64,
    pos: u64,
}

impl Read for Sparse {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let (data, offset) = if self.pos < self.head.len() as u64 {
            (&self.head, self.pos as usize)
        } else if self.pos >= self.tail_start && self.pos < self.tail_start + self.tail.len() as u64
        {
            (&self.tail, (self.pos - self.tail_start) as usize)
        } else if self.pos >= self.size {
            return Ok(0);
        } else {
            return Err(std::io::Error::other("not read"));
        };
        let n = buf.len().min(data.len() - offset);
        buf[..n].copy_from_slice(&data[offset..offset + n]);
        self.pos += n as u64;
        Ok(n)
    }
}

impl Seek for Sparse {
    fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
        let next = match pos {
            SeekFrom::Start(p) => Some(p),
            SeekFrom::End(d) => self.size.checked_add_signed(d),
            SeekFrom::Current(d) => self.pos.checked_add_signed(d),
        }
        .ok_or_else(|| std::io::Error::other("invalid seek"))?;
        self.pos = next;
        Ok(next)
    }
}

/// Sources of a remote job's files, opened right before transferring.
pub(crate) struct RemoteSources {
    /// AllDebrid: download links are unlocked again on every open (they
    /// expire).
    alldebrid: Option<(AllDebridProvider, ResolvedLink)>,
    files: Vec<Slot>,
}

enum Slot {
    Ready(Arc<dyn ByteSource>),
    /// A file of the resolved link.
    AllDebrid(usize),
}

impl RemoteSources {
    pub(crate) async fn open(&self, i: usize) -> Result<Arc<dyn ByteSource>, SourceError> {
        match (&self.files[i], &self.alldebrid) {
            (Slot::Ready(s), _) => Ok(Arc::clone(s)),
            (Slot::AllDebrid(j), Some((provider, resolved))) => {
                Ok(Arc::from(provider.open_file(resolved, *j).await?))
            }
            (Slot::AllDebrid(_), None) => Err(SourceError::Unexpected("no link".into())),
        }
    }
}

/// The resolved file that is `want`: by provider id, else by name, folders
/// and size. In a batch, require the id to avoid substituting another link.
fn find_resolved(resolved: &ResolvedLink, want: &RemoteFileRef, require_id: bool) -> Option<usize> {
    let same_size = |s: Option<u64>| s.is_none_or(|s| s == want.size);
    let by_id = want.source_file_id.as_ref().and_then(|id| {
        resolved
            .files
            .iter()
            .position(|f| f.source_file_id.as_ref() == Some(id) && same_size(f.size))
    });
    if by_id.is_some() || require_id {
        return by_id;
    }
    resolved
        .files
        .iter()
        .position(|f| f.name == want.name && f.path == want.path && same_size(f.size))
}

/// Opens one volume of a set: its bytes and how the job refers to it.
type OpenVolume<'a> = Box<
    dyn Fn(usize) -> BoxFuture<'a, Result<(Volume, RemoteFileRef), WorkerError>> + Send + Sync + 'a,
>;

fn rar_error(e: RarError) -> WorkerError {
    match e {
        RarError::Source(e) => WorkerError::Source(e),
        e => WorkerError::Other(e.code().into()),
    }
}

/// Name of the stored password of an archive (links and archives on this
/// computer; an NZB brings its own).
fn archive_secret(origin: &RemoteOrigin, first_volume: &str) -> String {
    let id = crate::runner::stable_id(&["archive-password", &origin.key(), first_volume]);
    format!("archive.{}.password", &id[..id.len().min(32)])
}

/// The password of an NZB (`<meta type="password">`).
fn nzb_password(nzb: &Nzb) -> Option<String> {
    nzb.meta
        .iter()
        .find(|(k, v)| k.eq_ignore_ascii_case("password") && !v.is_empty())
        .map(|(_, v)| v.clone())
}

/// Opens member `want` of the set of `volumes`, checking it is the same.
async fn open_member(
    archive: &ArchiveRef,
    volumes: Vec<Volume>,
    password: Option<&str>,
    want: &RemoteFileRef,
) -> Result<Arc<dyn ByteSource>, WorkerError> {
    let missing = || WorkerError::Other("remote_file_missing".into());
    let a = Archive::open(archive.kind.into(), volumes, password, &archive.member)
        .await
        .map_err(rar_error)?;
    let i = a
        .members
        .iter()
        .position(|m| m.name == archive.member && m.size == want.size)
        .ok_or_else(missing)?;
    Ok(Arc::new(a.source(i).map_err(rar_error)?))
}

/// Folders and file name of `path` under `root`, if it is under it.
fn relative_parts(root: &Path, path: &Path) -> Option<(Vec<String>, String)> {
    let rel = path.strip_prefix(root).ok()?;
    let mut parts: Vec<String> = rel
        .components()
        .map(|c| c.as_os_str().to_str().map(str::to_string))
        .collect::<Option<_>>()?;
    let name = parts.pop()?;
    Some((parts, name))
}

/// Path on this computer of a file listed from `root`, refusing anything
/// that is not a plain name.
fn disk_path(root: &Path, f: &RemoteFileRef) -> Result<PathBuf, WorkerError> {
    let mut p = root.to_path_buf();
    for part in f.path.iter().chain(std::iter::once(&f.name)) {
        if !clean_name(part) {
            return Err(WorkerError::Other("remote_file_missing".into()));
        }
        p.push(part);
    }
    Ok(p)
}

fn disk_files(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<_> = rd.flatten().map(|e| e.path()).collect();
    entries.sort();
    for p in entries {
        if out.len() >= MAX_DISK_FILES {
            return;
        }
        let Ok(meta) = std::fs::symlink_metadata(&p) else {
            continue;
        };
        if meta.is_dir() && depth < 6 {
            disk_files(&p, depth + 1, out);
        } else if meta.is_file() {
            out.push(p);
        }
    }
}

impl WorkerContext {
    fn direct_http_client(&self) -> Result<reqwest::Client, WorkerError> {
        let proxy = self.proxy_for(crate::config::ProxyProvider::Direct)?;
        reborn_providers::net_guard::guarded_bulk_client_with_proxy(
            self.overrides.policy,
            reborn_providers::http::USER_AGENT,
            proxy.as_ref(),
        )
        .map_err(|e| WorkerError::Other(reborn_core::redact(&e.to_string())))
    }

    fn direct_digest(urls: &[&str]) -> String {
        let payload = urls.join("\n");
        data_encoding::HEXLOWER.encode(&sha2::Sha256::digest(payload.as_bytes()))
    }

    fn direct_secret_name(digest: &str) -> Option<String> {
        (digest.len() == 64 && digest.bytes().all(|b| b.is_ascii_hexdigit()))
            .then(|| format!("direct.{digest}"))
    }

    fn map_direct_source_error(error: SourceError) -> WorkerError {
        match error {
            SourceError::Unsupported(code) if code == "direct_link_not_file" => {
                WorkerError::Other("direct_link_not_file".into())
            }
            SourceError::Expired => WorkerError::Other("direct_link_missing".into()),
            SourceError::Blocked(_) => WorkerError::Other("direct_link_invalid".into()),
            error => WorkerError::Source(error),
        }
    }

    fn direct_source(&self, client: &reqwest::Client, url: &str) -> Arc<HttpByteSource> {
        Arc::new(
            HttpByteSource::with_client(
                client.clone(),
                reborn_core::Secret::new(url.to_string()),
                self.overrides.policy,
            )
            .with_file_responses_only(),
        )
    }

    async fn open_direct_range(
        &self,
        source: &dyn ByteSource,
        start: u64,
        end: u64,
        attempts: u32,
    ) -> Result<reborn_providers::OpenedStream, WorkerError> {
        self.with_retries(attempts, || source.open_range(start, end))
            .await
            .map_err(|e| match e {
                WorkerError::Source(e) => Self::map_direct_source_error(e),
                other => other,
            })
    }

    /// Lists direct HTTP(S) files without AllDebrid. URLs are kept in the
    /// secret store; only their content digest is persisted with the job.
    pub async fn list_remote_direct(
        &self,
        links: &str,
        password: Option<&str>,
    ) -> Result<RemoteListing, WorkerError> {
        self.list_remote_direct_with_fallback(links, password, false)
            .await?
            .0
            .into_iter()
            .next()
            .ok_or_else(|| WorkerError::Other("direct_link_invalid".into()))
    }

    /// Lists direct links. With approval, archive sets can be saved to disk
    /// when a server does not honor byte ranges.
    pub async fn list_remote_direct_with_fallback(
        &self,
        links: &str,
        password: Option<&str>,
        allow_download: bool,
    ) -> Result<(Vec<RemoteListing>, Option<PathBuf>), WorkerError> {
        self.list_remote_direct_controlled(
            links,
            password,
            allow_download,
            &DirectDownloadControl::default(),
        )
        .await
    }

    pub async fn list_remote_direct_controlled(
        &self,
        links: &str,
        password: Option<&str>,
        allow_download: bool,
        control: &DirectDownloadControl,
    ) -> Result<(Vec<RemoteListing>, Option<PathBuf>), WorkerError> {
        let (listing, volumes) = tokio::select! {
            biased;
            _ = control.cancelled() => Err(crate::direct_download::download_cancelled()),
            result = self.prepare_remote_direct(links, password, allow_download) => result,
        }?;
        let mut listings = vec![listing];
        let Some(volumes) = volumes else {
            return Ok((listings, None));
        };
        // Let staging finish pending filesystem operations before it removes a partial file.
        let folder = crate::direct_download::stage_volumes(self, volumes, control).await?;
        let disk_listings = tokio::select! {
            biased;
            _ = control.cancelled() => Err(crate::direct_download::download_cancelled()),
            result = self.list_disk_archives(std::slice::from_ref(&folder), password) => result,
        }?;
        listings.extend(disk_listings);
        Ok((listings, Some(folder)))
    }

    async fn prepare_remote_direct(
        &self,
        links: &str,
        password: Option<&str>,
        allow_download: bool,
    ) -> Result<
        (
            RemoteListing,
            Option<Vec<crate::direct_download::DownloadVolume>>,
        ),
        WorkerError,
    > {
        let mut urls = BTreeSet::new();
        for raw in links.split_whitespace() {
            let url = url::Url::parse(raw)
                .map_err(|_| WorkerError::Other("direct_link_invalid".into()))?;
            reborn_providers::net_guard::check_url(&url, self.overrides.policy)
                .map_err(|_| WorkerError::Other("direct_link_invalid".into()))?;
            urls.insert(raw);
            if urls.len() > MAX_REMOTE_FILES {
                return Err(WorkerError::Other("too_many_links".into()));
            }
        }
        if urls.is_empty() {
            return Err(WorkerError::Other("direct_link_invalid".into()));
        }
        let urls: Vec<_> = urls.into_iter().collect();
        let digest = Self::direct_digest(&urls);
        let secret_ref = Self::direct_secret_name(&digest).expect("SHA-256 is lowercase hex");
        let origin = RemoteOrigin::Direct { digest };
        let client = self.direct_http_client()?;
        let mut listing = RemoteListing {
            origin,
            files: Vec::new(),
            archives: 0,
            locked: 0,
            skipped: Vec::new(),
            incomplete: Vec::new(),
        };
        let mut candidates = Vec::new();
        let mut candidate_sources = BTreeMap::new();
        for (i, &url) in urls.iter().enumerate() {
            let source = self.direct_source(&client, url);
            let opened = match self
                .open_direct_range(source.as_ref(), 0, 1, LIST_ATTEMPTS)
                .await
            {
                Err(WorkerError::Source(SourceError::Changed)) => self
                    .with_retries(LIST_ATTEMPTS, || source.open(0))
                    .await
                    .map_err(|error| match error {
                        WorkerError::Source(error) => Self::map_direct_source_error(error),
                        other => other,
                    })?,
                result => result?,
            };
            let size = opened
                .validators
                .size
                .filter(|s| *s > 0)
                .ok_or_else(|| WorkerError::Other("direct_size_unknown".into()))?;
            let hints = opened.name_hints;
            drop(opened.stream);
            let name = hints
                .content_disposition
                .filter(|n| clean_name(n) && classify(n) != FileClass::Unknown)
                .or_else(|| hints.url_path.filter(|n| clean_name(n)))
                .unwrap_or_default();
            let class = classify(&name);
            if class == FileClass::Archive {
                candidates.push((i, name.clone()));
                candidate_sources.insert(i, (name, size, source));
                continue;
            }
            if class == FileClass::Other {
                continue;
            }
            let (sniffed_ext, media) = if matches!(class, FileClass::Video | FileClass::Unknown) {
                probe_source(source.as_ref(), size, &name).await
            } else {
                (None, None)
            };
            let name = if class == FileClass::Unknown {
                let Some(ext) = &sniffed_ext else {
                    continue;
                };
                // An opaque last URL segment may contain part of the credential.
                format!("direct_file_{}.{ext}", i + 1)
            } else {
                name
            };
            listing.files.push(RemoteListedFile {
                file: RemoteFileRef {
                    index: i,
                    name,
                    path: Vec::new(),
                    size,
                    source_file_id: None,
                    archive: None,
                },
                sniffed_ext,
                media,
            });
        }
        let sets = reborn_rar::group_volumes(&candidates);
        let complete: BTreeSet<usize> = sets
            .iter()
            .filter(|s| s.complete)
            .flat_map(|s| s.volumes.iter().copied())
            .collect();
        let mut range_failure = false;
        for (i, (_, size, source)) in &candidate_sources {
            if !complete.contains(i) || *size <= 1 {
                continue;
            }
            match self
                .open_direct_range(source.as_ref(), 1, 2, LIST_ATTEMPTS)
                .await
            {
                Ok(range) if range.range_supported && range.start_offset == 1 => {}
                Ok(_) | Err(WorkerError::Source(SourceError::Changed)) => range_failure = true,
                Err(error) => return Err(error),
            }
        }
        if range_failure && !allow_download {
            return Err(WorkerError::Other("direct_ranges_required".into()));
        }
        let volumes = if range_failure {
            let volumes = candidate_sources
                .iter()
                .filter(|(i, _)| complete.contains(i))
                .map(
                    |(_, (name, size, source))| crate::direct_download::DownloadVolume {
                        name: name.clone(),
                        size: *size,
                        source: source.clone(),
                    },
                )
                .collect();
            candidates.retain(|(i, _)| !complete.contains(i));
            candidate_sources.retain(|i, _| !complete.contains(i));
            Some(volumes)
        } else {
            None
        };
        if !candidates.is_empty() {
            let sources_for_open = candidate_sources;
            let open: OpenVolume<'_> = Box::new(move |i| {
                let Some((name, size, source)) = sources_for_open.get(&i).cloned() else {
                    return Box::pin(async {
                        Err(WorkerError::Other("direct_link_missing".into()))
                    });
                };
                Box::pin(async move {
                    Ok((
                        Volume::new(source, size),
                        RemoteFileRef {
                            index: i,
                            name,
                            path: Vec::new(),
                            size,
                            source_file_id: None,
                            archive: None,
                        },
                    ))
                })
            });
            self.list_sets(
                &mut listing,
                &candidates,
                open,
                password,
                true,
                VOLUME_OPENS,
            )
            .await;
        }
        if !listing.files.is_empty() {
            self.secrets
                .set_job_secret(&secret_ref, &reborn_core::Secret::new(urls.join("\n")))?;
        }
        Ok((listing, volumes))
    }

    /// Usenet account NZB articles are read from, plus the other download
    /// accounts asked for articles it lacks.
    pub(crate) fn download_nntp(&self) -> Result<(NntpConfig, Vec<NntpConfig>), WorkerError> {
        let nntp = self.nntp_config(self.source_profile()?)?;
        let fallbacks = self
            .config
            .download_profiles()
            .into_iter()
            .skip(1)
            .map(|p| self.nntp_config(p))
            .collect::<Result<Vec<_>, _>>()?;
        Ok((nntp, fallbacks))
    }

    /// The password for a set: the one given (stored for later when it
    /// works), else the one stored when the set was added.
    fn set_password(
        &self,
        origin: &RemoteOrigin,
        first: &str,
        given: Option<&str>,
    ) -> Option<String> {
        if let Some(p) = given.filter(|p| !p.is_empty()) {
            return Some(p.to_string());
        }
        self.secrets
            .get(&archive_secret(origin, first))
            .ok()
            .flatten()
            .map(|s| s.expose().to_string())
    }

    /// Adds to `listing` the videos and subtitles inside the volume sets
    /// among `candidates` (`(id, name)`), reading their headers through
    /// `open`. Archives that cannot be read are counted.
    async fn list_sets(
        &self,
        listing: &mut RemoteListing,
        candidates: &[(usize, String)],
        open: OpenVolume<'_>,
        password: Option<&str>,
        remember_password: bool,
        opens: usize,
    ) {
        let opens = opens.clamp(1, MAX_VOLUME_OPENS);
        let sets = reborn_rar::group_volumes(candidates);
        let grouped: std::collections::HashSet<usize> = sets
            .iter()
            .flat_map(|s| s.volumes.iter().copied())
            .collect();
        // Unsupported formats such as .7z and split ZIP volumes.
        listing.archives += candidates
            .iter()
            .filter(|(id, _)| !grouped.contains(id))
            .count();
        for set in sets {
            if !set.complete {
                listing.incomplete(&set.name);
                continue;
            }
            let opening: Vec<_> = set.volumes.iter().map(|id| open(*id)).collect();
            let opened: Result<Vec<(Volume, RemoteFileRef)>, WorkerError> =
                stream::iter(opening).buffered(opens).try_collect().await;
            let Ok(opened) = opened else {
                listing.archives += 1;
                continue;
            };
            let (volumes, refs): (Vec<Volume>, Vec<RemoteFileRef>) = opened.into_iter().unzip();
            let first = refs[0].name.clone();
            let password = self.set_password(&listing.origin, &first, password);
            let kind = match set.kind {
                SetKind::Rar => ArchiveKind::Rar,
                SetKind::Split => ArchiveKind::Split,
                SetKind::Zip => ArchiveKind::Zip,
            };
            let archive =
                match Archive::open(set.kind, volumes, password.as_deref(), &set.name).await {
                    Ok(a) => a,
                    Err(RarError::NeedsPassword | RarError::WrongPassword) => {
                        listing.locked += 1;
                        continue;
                    }
                    Err(RarError::MissingVolume) => {
                        listing.incomplete(&refs[0].name);
                        continue;
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, "archive cannot be read");
                        listing.archives += 1;
                        continue;
                    }
                };
            if remember_password
                && kind != ArchiveKind::Zip
                && let Some(p) = &password
                && archive.members.iter().any(|m| m.encrypted)
            {
                let key = archive_secret(&listing.origin, &first);
                let secret = reborn_core::Secret::new(p.clone());
                let staged_disk = matches!(&listing.origin, RemoteOrigin::Disk { root }
                    if root.starts_with(self.paths.data_dir.join("direct-downloads")));
                let _ = if matches!(listing.origin, RemoteOrigin::Direct { .. }) || staged_disk {
                    self.secrets.set_job_secret(&key, &secret)
                } else {
                    self.secrets.set(&key, &secret)
                };
            }
            let mut unreadable = false;
            let mut wanted = Vec::new();
            for (i, m) in archive.members.iter().enumerate() {
                let name = m.file_name();
                if !clean_name(name) || m.size == 0 {
                    continue;
                }
                let class = classify(name);
                match class {
                    FileClass::Other => continue,
                    FileClass::Archive => {
                        unreadable = true;
                        continue;
                    }
                    _ if !m.stored => {
                        unreadable = true;
                        continue;
                    }
                    _ => {}
                }
                wanted.push((i, class));
            }
            // the container headers of several members at once (each one
            // reads its own volumes)
            let archive_ref = &archive;
            let probes: Vec<_> = wanted
                .iter()
                .map(|&(i, class)| async move {
                    let m = &archive_ref.members[i];
                    if !matches!(class, FileClass::Video | FileClass::Unknown) {
                        return (None, None);
                    }
                    match archive_ref.source(i) {
                        Ok(source) => probe_source(&source, m.size, m.file_name()).await,
                        Err(_) => (None, None),
                    }
                })
                .collect();
            let probed: Vec<_> = stream::iter(probes)
                .buffered(MEMBER_PROBES.min(opens))
                .collect()
                .await;
            for ((i, class), (sniffed_ext, media)) in wanted.into_iter().zip(probed) {
                let m = &archive.members[i];
                let name = m.file_name();
                if class == FileClass::Unknown && sniffed_ext.is_none() {
                    listing.skip(name);
                    continue;
                }
                let mut folders = m.folders();
                if folders.is_empty() {
                    folders = refs[0].path.clone();
                }
                listing.files.push(RemoteListedFile {
                    file: RemoteFileRef {
                        index: refs[0].index,
                        name: name.to_string(),
                        path: folders,
                        size: m.size,
                        source_file_id: None,
                        archive: Some(Box::new(ArchiveRef {
                            kind,
                            volumes: refs.clone(),
                            member: m.name.clone(),
                        })),
                    },
                    sniffed_ext,
                    media,
                });
            }
            if unreadable {
                listing.archives += 1;
            }
        }
    }

    async fn resolve_upload_links(
        &self,
        provider: &AllDebridProvider,
        links: &[String],
        attempts: u32,
    ) -> Result<ResolvedLink, WorkerError> {
        if let [link] = links {
            return self.with_retries(attempts, || provider.resolve(link)).await;
        }

        let mut files = Vec::new();
        let mut normalized = Vec::with_capacity(links.len());
        for link in links {
            let resolved = self
                .with_retries(attempts, || provider.resolve(link))
                .await?;
            if files.len() + resolved.files.len() > MAX_REMOTE_FILES {
                return Err(WorkerError::Other("too_many_files".into()));
            }
            normalized.push(resolved.normalized_link);
            files.extend(resolved.files);
        }
        Ok(ResolvedLink {
            provider: "alldebrid".into(),
            normalized_link: normalized.join("\n"),
            source_id: None,
            files,
        })
    }

    /// Lists the videos and subtitles of one or more AllDebrid links and reads
    /// their container headers in streaming. Links can hold separate volumes
    /// of the same archive. `password` opens encrypted archives.
    pub async fn list_remote_link(
        &self,
        link: &str,
        password: Option<&str>,
    ) -> Result<RemoteListing, WorkerError> {
        let mut unique = BTreeMap::new();
        for raw in link.split_whitespace() {
            let normalized = reborn_provider_alldebrid::normalize_link(raw)
                .filter(|_| !crate::runner::is_nzb_index_link(raw))
                .ok_or_else(|| WorkerError::Other("unsupported_link".into()))?;
            unique.entry(normalized).or_insert(raw);
            if unique.len() > MAX_REMOTE_FILES {
                return Err(WorkerError::Other("too_many_links".into()));
            }
        }
        if unique.is_empty() {
            return Err(WorkerError::Other("unsupported_link".into()));
        }
        // Keep indices stable when links are pasted in a different order.
        // AllDebrid still receives the original URL, including its query.
        let links: Vec<_> = unique.into_values().map(str::to_string).collect();
        let provider = self.alldebrid()?;
        let resolved = self
            .resolve_upload_links(&provider, &links, LIST_ATTEMPTS)
            .await?;
        let multiple = links.len() > 1;
        let origin = if let [link] = links.as_slice() {
            RemoteOrigin::AllDebrid { link: link.clone() }
        } else {
            RemoteOrigin::AllDebridLinks { links }
        };
        let mut listing = RemoteListing {
            origin,
            files: Vec::new(),
            archives: 0,
            locked: 0,
            skipped: Vec::new(),
            incomplete: Vec::new(),
        };
        let mut candidate_paths: BTreeMap<&[String], Vec<(usize, String)>> = BTreeMap::new();
        for (i, f) in resolved.files.iter().enumerate().take(MAX_REMOTE_FILES) {
            if !clean_name(&f.name) {
                continue;
            }
            let class = classify(&f.name);
            match class {
                FileClass::Archive => {
                    candidate_paths
                        .entry(if multiple { &f.path } else { &[] })
                        .or_default()
                        .push((i, f.name.clone()));
                    continue;
                }
                FileClass::Other => continue,
                _ => {}
            }
            let size = match f.size {
                Some(s) => Some(s),
                None => crate::runner::server_size(&provider, &resolved, i).await,
            };
            let Some(size) = size.filter(|s| *s > 0) else {
                continue;
            };
            let file = RemoteFileRef {
                index: i,
                name: f.name.clone(),
                path: f.path.clone(),
                size,
                source_file_id: f.source_file_id.clone(),
                archive: None,
            };
            let (sniffed_ext, media) = if matches!(class, FileClass::Video | FileClass::Unknown) {
                match provider.open_file(&resolved, i).await {
                    Ok(source) => probe_source(source.as_ref(), size, &f.name).await,
                    Err(_) => (None, None),
                }
            } else {
                (None, None)
            };
            if class == FileClass::Unknown && sniffed_ext.is_none() {
                listing.skip(&f.name);
                continue;
            }
            listing.files.push(RemoteListedFile {
                file,
                sniffed_ext,
                media,
            });
        }
        if !candidate_paths.is_empty() {
            let (p, r) = (&provider, &resolved);
            for path_candidates in candidate_paths.values() {
                let open: OpenVolume<'_> = Box::new(move |i| {
                    Box::pin(async move {
                        let f = &r.files[i];
                        let size = match f.size {
                            Some(s) => Some(s),
                            None => crate::runner::server_size(p, r, i).await,
                        };
                        let size =
                            size.ok_or_else(|| WorkerError::Other("remote_file_missing".into()))?;
                        let source = self
                            .with_retries(LIST_ATTEMPTS, || p.open_file(r, i))
                            .await?;
                        let file = RemoteFileRef {
                            index: i,
                            name: f.name.clone(),
                            path: f.path.clone(),
                            size,
                            source_file_id: f.source_file_id.clone(),
                            archive: None,
                        };
                        Ok((Volume::new(Arc::from(source), size), file))
                    })
                });
                self.list_sets(
                    &mut listing,
                    path_candidates,
                    open,
                    password,
                    true,
                    VOLUME_OPENS,
                )
                .await;
            }
        }
        Ok(listing)
    }

    /// Lists the videos and subtitles of an NZB file on this computer, with
    /// their real names (read from the first article) and headers. Archives
    /// are opened with the NZB's password.
    pub async fn list_remote_nzb(&self, path: &Path) -> Result<RemoteListing, WorkerError> {
        let (nzb, sha256) = read_nzb(path)?;
        let (nntp, fallbacks) = self.download_nntp()?;
        let password = nzb_password(&nzb);
        let mut listing = RemoteListing {
            origin: RemoteOrigin::Nzb {
                path: path.to_path_buf(),
                sha256,
            },
            files: Vec::new(),
            archives: 0,
            locked: 0,
            skipped: Vec::new(),
            incomplete: Vec::new(),
        };
        let mut candidates = Vec::new();
        for (i, file) in nzb.files.iter().enumerate().take(MAX_REMOTE_FILES) {
            // Skip what the subject already says is not media, without
            // touching Usenet.
            let published = reborn_nzb::published_file_name(&file.subject);
            match classify(published) {
                FileClass::Archive => {
                    candidates.push((i, published.to_string()));
                    continue;
                }
                FileClass::Other => continue,
                _ => {}
            }
            let (source, size, name) = self
                .with_retries(LIST_ATTEMPTS, || {
                    NzbByteSource::inspect_with_fallbacks(
                        nntp.clone(),
                        fallbacks.clone(),
                        file.clone(),
                    )
                })
                .await?;
            let class = classify(&name);
            match class {
                FileClass::Archive => {
                    candidates.push((i, name));
                    continue;
                }
                FileClass::Other => continue,
                _ if size == 0 || !clean_name(&name) => continue,
                _ => {}
            }
            let (sniffed_ext, media) = if matches!(class, FileClass::Video | FileClass::Unknown) {
                let source = source.with_fetch(NzbFetch::SEQUENTIAL);
                probe_source(&source, size, &name).await
            } else {
                (None, None)
            };
            if class == FileClass::Unknown && sniffed_ext.is_none() {
                listing.skip(&name);
                continue;
            }
            listing.files.push(RemoteListedFile {
                file: RemoteFileRef {
                    index: i,
                    name,
                    path: Vec::new(),
                    size,
                    source_file_id: None,
                    archive: None,
                },
                sniffed_ext,
                media,
            });
        }
        if !candidates.is_empty() {
            let (files, nntp, fallbacks) = (&nzb.files, &nntp, &fallbacks);
            let open: OpenVolume<'_> = Box::new(move |i| {
                Box::pin(async move {
                    let (source, size, name) = self
                        .with_retries(LIST_ATTEMPTS, || {
                            NzbByteSource::inspect_with_fallbacks(
                                nntp.clone(),
                                fallbacks.clone(),
                                files[i].clone(),
                            )
                        })
                        .await?;
                    let head = source.head();
                    let mut volume =
                        Volume::new(Arc::new(source.with_fetch(NzbFetch::SEQUENTIAL)), size);
                    volume.head = Some(head);
                    let file = RemoteFileRef {
                        index: i,
                        name,
                        path: Vec::new(),
                        size,
                        source_file_id: None,
                        archive: None,
                    };
                    Ok((volume, file))
                })
            });
            // as many volumes at once as the download account allows
            let opens = self
                .source_profile()
                .map(|p| p.connections())
                .unwrap_or(VOLUME_OPENS);
            self.list_sets(
                &mut listing,
                &candidates,
                open,
                password.as_deref(),
                false,
                opens,
            )
            .await;
        }
        Ok(listing)
    }

    /// Lists the videos and subtitles inside the archives (volume sets)
    /// under `paths` (files or folders on this computer): one listing per
    /// path that holds archives.
    pub async fn list_disk_archives(
        &self,
        paths: &[PathBuf],
        password: Option<&str>,
    ) -> Result<Vec<RemoteListing>, WorkerError> {
        let mut out = Vec::new();
        for p in paths {
            if !p.is_absolute() {
                continue;
            }
            let Ok(meta) = std::fs::symlink_metadata(p) else {
                continue;
            };
            let (root, mut files) = if meta.is_dir() {
                let mut files = Vec::new();
                disk_files(p, 0, &mut files);
                (p.clone(), files)
            } else if meta.is_file()
                && reborn_rar::is_volume_name(&p.file_name().unwrap_or_default().to_string_lossy())
            {
                // one volume picked: its whole set comes along
                let folder = p.parent().map(Path::to_path_buf).unwrap_or_default();
                let mut files = Vec::new();
                if let Ok(rd) = std::fs::read_dir(&folder) {
                    files = rd
                        .flatten()
                        .map(|e| e.path())
                        .filter(|f| f.is_file())
                        .collect();
                }
                (folder, files)
            } else {
                continue;
            };
            files.sort();
            // volumes are grouped by folder: ids index `files`
            let mut by_folder: std::collections::BTreeMap<PathBuf, Vec<(usize, String)>> =
                Default::default();
            for (i, f) in files.iter().enumerate() {
                let name = f
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned();
                if classify(&name) == FileClass::Archive {
                    let folder = f.parent().map(Path::to_path_buf).unwrap_or_default();
                    by_folder.entry(folder).or_default().push((i, name));
                }
            }
            if by_folder.is_empty() {
                continue;
            }
            let mut listing = RemoteListing {
                origin: RemoteOrigin::Disk { root: root.clone() },
                files: Vec::new(),
                archives: 0,
                locked: 0,
                skipped: Vec::new(),
                incomplete: Vec::new(),
            };
            for candidates in by_folder.values() {
                let (files, root) = (&files, &root);
                let open: OpenVolume<'_> = Box::new(move |i| {
                    Box::pin(async move {
                        let path = &files[i];
                        let size = std::fs::metadata(path)?.len();
                        let (folders, name) = relative_parts(root, path)
                            .ok_or_else(|| WorkerError::Other("remote_file_missing".into()))?;
                        let file = RemoteFileRef {
                            index: i,
                            name,
                            path: folders,
                            size,
                            source_file_id: None,
                            archive: None,
                        };
                        Ok((
                            Volume::new(Arc::new(LocalFileSource::new(path)), size),
                            file,
                        ))
                    })
                });
                self.list_sets(&mut listing, candidates, open, password, true, VOLUME_OPENS)
                    .await;
            }
            out.push(listing);
        }
        Ok(out)
    }

    /// Opens the origin of a remote job for the files `wanted`, checking
    /// they are still the same (name and size).
    pub(crate) async fn prepare_remote(
        &self,
        origin: &RemoteOrigin,
        wanted: &[&RemoteFileRef],
        fetch: NzbFetch,
        max_attempts: u32,
    ) -> Result<RemoteSources, WorkerError> {
        let missing = || WorkerError::Other("remote_file_missing".into());
        match origin {
            RemoteOrigin::Direct { digest } => {
                let secret_ref = Self::direct_secret_name(digest)
                    .ok_or_else(|| WorkerError::Other("direct_link_missing".into()))?;
                let saved = self
                    .secrets
                    .get(&secret_ref)?
                    .ok_or_else(|| WorkerError::Other("direct_link_missing".into()))?;
                let urls: Vec<_> = saved.expose().lines().collect();
                let actual = Self::direct_digest(&urls);
                if &actual != digest {
                    return Err(WorkerError::Other("direct_link_missing".into()));
                }
                let client = self.direct_http_client()?;
                let open_file = |f: &RemoteFileRef| -> Result<Arc<HttpByteSource>, WorkerError> {
                    let url = urls.get(f.index).ok_or_else(missing)?;
                    Ok(self.direct_source(&client, url))
                };
                let mut files = Vec::with_capacity(wanted.len());
                for w in wanted {
                    let Some(archive) = &w.archive else {
                        let source = open_file(w)?;
                        let opened = self
                            .open_direct_range(source.as_ref(), 0, 1, max_attempts)
                            .await?;
                        if opened.validators.size != Some(w.size) {
                            return Err(missing());
                        }
                        files.push(Slot::Ready(source));
                        continue;
                    };
                    let mut volumes = Vec::with_capacity(archive.volumes.len());
                    for v in &archive.volumes {
                        let source = open_file(v)?;
                        let start = u64::from(v.size > 1);
                        let opened = self
                            .open_direct_range(source.as_ref(), start, start + 1, max_attempts)
                            .await?;
                        if opened.validators.size != Some(v.size) {
                            return Err(missing());
                        }
                        if opened.start_offset != start {
                            return Err(WorkerError::Other("direct_ranges_required".into()));
                        }
                        volumes.push(Volume::new(source, v.size));
                    }
                    let password = self.set_password(origin, &archive.volumes[0].name, None);
                    files.push(Slot::Ready(
                        open_member(archive, volumes, password.as_deref(), w).await?,
                    ));
                }
                Ok(RemoteSources {
                    alldebrid: None,
                    files,
                })
            }
            RemoteOrigin::AllDebrid { .. } | RemoteOrigin::AllDebridLinks { .. } => {
                let links = match origin {
                    RemoteOrigin::AllDebrid { link } => std::slice::from_ref(link),
                    RemoteOrigin::AllDebridLinks { links } => links,
                    _ => unreachable!(),
                };
                let provider = self.alldebrid()?;
                let resolved = self
                    .resolve_upload_links(&provider, links, max_attempts)
                    .await?;
                let require_id = matches!(origin, RemoteOrigin::AllDebridLinks { .. });
                let mut files = Vec::with_capacity(wanted.len());
                for w in wanted {
                    let Some(archive) = &w.archive else {
                        files.push(Slot::AllDebrid(
                            find_resolved(&resolved, w, require_id).ok_or_else(missing)?,
                        ));
                        continue;
                    };
                    let mut volumes = Vec::new();
                    for v in &archive.volumes {
                        let j = find_resolved(&resolved, v, require_id).ok_or_else(missing)?;
                        let source = self
                            .with_retries(max_attempts, || provider.open_file(&resolved, j))
                            .await?;
                        volumes.push(Volume::new(Arc::from(source), v.size));
                    }
                    let first = &archive.volumes[0].name;
                    let password = self.set_password(origin, first, None);
                    files.push(Slot::Ready(
                        open_member(archive, volumes, password.as_deref(), w).await?,
                    ));
                }
                Ok(RemoteSources {
                    alldebrid: Some((provider, resolved)),
                    files,
                })
            }
            RemoteOrigin::Nzb { path, sha256 } => {
                let (nzb, actual) = read_nzb(path)?;
                if &actual != sha256 {
                    return Err(WorkerError::Other("nzb_changed".into()));
                }
                let password = nzb_password(&nzb);
                let (nntp, fallbacks) = self.download_nntp()?;
                let open_file = |f: &RemoteFileRef| {
                    let file = nzb.files.get(f.index).cloned();
                    let (nntp, fallbacks, fetch) = (nntp.clone(), fallbacks.clone(), fetch.clone());
                    let (name, size) = (f.name.clone(), f.size);
                    async move {
                        let file = file.ok_or_else(missing)?;
                        let (source, got_size, got_name) = self
                            .with_retries(max_attempts, || {
                                NzbByteSource::inspect_with_fallbacks(
                                    nntp.clone(),
                                    fallbacks.clone(),
                                    file.clone(),
                                )
                            })
                            .await?;
                        if got_size != size || got_name != name {
                            return Err(missing());
                        }
                        let head = source.head();
                        let mut v = Volume::new(Arc::new(source.with_fetch(fetch)), size);
                        v.head = Some(head);
                        Ok::<_, WorkerError>(v)
                    }
                };
                let mut files = Vec::with_capacity(wanted.len());
                for w in wanted {
                    let Some(archive) = &w.archive else {
                        files.push(Slot::Ready(open_file(w).await?.source));
                        continue;
                    };
                    let opening: Vec<_> = archive.volumes.iter().map(&open_file).collect();
                    let volumes: Vec<Volume> = stream::iter(opening)
                        .buffered(VOLUME_OPENS)
                        .try_collect()
                        .await?;
                    files.push(Slot::Ready(
                        open_member(archive, volumes, password.as_deref(), w).await?,
                    ));
                }
                Ok(RemoteSources {
                    alldebrid: None,
                    files,
                })
            }
            RemoteOrigin::Disk { root } => {
                let open_file = |f: &RemoteFileRef| -> Result<Volume, WorkerError> {
                    let path = disk_path(root, f)?;
                    let size = std::fs::metadata(&path).map_err(|_| missing())?.len();
                    if size != f.size {
                        return Err(missing());
                    }
                    Ok(Volume::new(Arc::new(LocalFileSource::new(path)), size))
                };
                let mut files = Vec::with_capacity(wanted.len());
                for w in wanted {
                    let Some(archive) = &w.archive else {
                        files.push(Slot::Ready(open_file(w)?.source));
                        continue;
                    };
                    let volumes = archive
                        .volumes
                        .iter()
                        .map(open_file)
                        .collect::<Result<Vec<_>, _>>()?;
                    let password = self.set_password(origin, &archive.volumes[0].name, None);
                    files.push(Slot::Ready(
                        open_member(archive, volumes, password.as_deref(), w).await?,
                    ));
                }
                Ok(RemoteSources {
                    alldebrid: None,
                    files,
                })
            }
        }
    }
}

/// True if a remote job of `origin` downloads from Usenet (shares accounts).
pub(crate) fn downloads_from_usenet(origin: Option<&RemoteOrigin>) -> bool {
    origin.is_some_and(RemoteOrigin::is_nzb)
}

/// Checks a remote job's NZB is still the one it was queued with.
pub(crate) fn nzb_unchanged(origin: &RemoteOrigin) -> Result<(), WorkerError> {
    if let RemoteOrigin::Nzb { path, sha256 } = origin {
        let (_, actual) = read_nzb(path)?;
        if &actual != sha256 {
            return Err(WorkerError::Other("nzb_changed".into()));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use bytes::Bytes;
    use reborn_providers::{OpenedStream, Validators};

    #[test]
    fn classifies_names() {
        for (name, class) in [
            ("Movie.2020.1080p.mkv", FileClass::Video),
            ("movie.MP4", FileClass::Video),
            ("movie.es.srt", FileClass::Subtitle),
            ("movie.part01.rar", FileClass::Archive),
            ("movie.rar", FileClass::Archive),
            ("movie.r00", FileClass::Archive),
            ("movie.mkv.001", FileClass::Archive),
            ("movie.7z", FileClass::Archive),
            ("movie.vol00+01.par2", FileClass::Other),
            ("movie.nfo", FileClass::Other),
            ("a8f3k2j1h9", FileClass::Unknown),
            ("Movie.2020", FileClass::Unknown),
        ] {
            assert_eq!(classify(name), class, "{name}");
        }
    }

    struct Mem(Vec<u8>);

    #[async_trait]
    impl ByteSource for Mem {
        async fn open(&self, offset: u64) -> Result<OpenedStream, SourceError> {
            self.open_range(offset, self.0.len() as u64).await
        }
        async fn open_range(&self, start: u64, end: u64) -> Result<OpenedStream, SourceError> {
            let data = self.0[start as usize..end as usize].to_vec();
            let chunks: Vec<Result<Bytes, SourceError>> = data
                .chunks(4096)
                .map(|c| Ok(Bytes::copy_from_slice(c)))
                .collect();
            Ok(OpenedStream {
                stream: futures::stream::iter(chunks).boxed(),
                start_offset: start,
                validators: Validators {
                    size: Some(self.0.len() as u64),
                    ..Default::default()
                },
                range_supported: true,
                name_hints: Default::default(),
            })
        }
    }

    fn el(id: u32, body: &[u8]) -> Vec<u8> {
        let idb = id.to_be_bytes();
        let skip = idb.iter().position(|b| *b != 0).unwrap_or(3);
        let mut v = idb[skip..].to_vec();
        v.push(0x01);
        v.extend_from_slice(&(body.len() as u64).to_be_bytes()[1..]);
        v.extend_from_slice(body);
        v
    }

    fn sample_mkv() -> Vec<u8> {
        let mut video = el(0xB0, &1920u64.to_be_bytes());
        video.extend(el(0xBA, &1080u64.to_be_bytes()));
        let mut track = el(0x83, &1u64.to_be_bytes());
        track.extend(el(0x86, b"V_MPEGH/ISO/HEVC"));
        track.extend(el(0xE0, &video));
        let mut segment = el(0x1549_A966, &el(0x7BA9, b"Inception (2010)"));
        segment.extend(el(0x1654_AE6B, &el(0xAE, &track)));
        // a big first cluster: the headers are found long before its end
        segment.extend(el(0x1F43_B675, &vec![0u8; 4 * 1024 * 1024]));
        let mut file = el(0x1A45_DFA3, &el(0x4282, b"matroska"));
        file.extend(el(0x1853_8067, &segment));
        file
    }

    fn mbox(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut v = ((body.len() + 8) as u32).to_be_bytes().to_vec();
        v.extend_from_slice(kind);
        v.extend_from_slice(body);
        v
    }

    /// An MP4 whose `moov` comes after an `mdat` larger than what is read
    /// from the start.
    fn sample_mp4_moov_last() -> Vec<u8> {
        let mut mvhd = vec![0u8; 24];
        mvhd[12..16].copy_from_slice(&1000u32.to_be_bytes());
        mvhd[16..20].copy_from_slice(&5_400_000u32.to_be_bytes());
        let mut vse = vec![0u8; 78];
        vse[24..26].copy_from_slice(&1920u16.to_be_bytes());
        vse[26..28].copy_from_slice(&1080u16.to_be_bytes());
        let vstsd = [vec![0u8; 8], mbox(b"avc1", &vse)].concat();
        let vtrak = mbox(
            b"trak",
            &mbox(
                b"mdia",
                &[
                    mbox(b"hdlr", &[0, 0, 0, 0, 0, 0, 0, 0, b'v', b'i', b'd', b'e']),
                    mbox(b"minf", &mbox(b"stbl", &mbox(b"stsd", &vstsd))),
                ]
                .concat(),
            ),
        );
        let moov = mbox(b"moov", &[mbox(b"mvhd", &mvhd), vtrak].concat());
        let mdat = vec![0u8; MAX_PROBE_BYTES as usize + 1024 * 1024];
        [mbox(b"ftyp", b"isom"), mbox(b"mdat", &mdat), moov].concat()
    }

    #[tokio::test]
    async fn probes_mkv_headers_from_the_start() {
        let mkv = sample_mkv();
        let size = mkv.len() as u64;
        let (ext, info) = probe_source(&Mem(mkv), size, "a8f3k2j1h9").await;
        assert_eq!(ext.as_deref(), Some("mkv"));
        let info = info.expect("headers");
        assert_eq!((info.width, info.height), (1920, 1080));
        assert_eq!(info.container_title, "Inception (2010)");
    }

    #[tokio::test]
    async fn probes_mp4_with_moov_at_the_end() {
        let mp4 = sample_mp4_moov_last();
        let size = mp4.len() as u64;
        let (ext, info) = probe_source(&Mem(mp4), size, "movie.mp4").await;
        assert_eq!(ext.as_deref(), Some("mp4"));
        let info = info.expect("headers from the tail");
        assert_eq!((info.width, info.height), (1920, 1080));
        assert_eq!(info.duration_secs, Some(5400));
    }

    #[tokio::test]
    async fn unknown_bytes_give_nothing() {
        let data = vec![7u8; 4096];
        let (ext, info) = probe_source(&Mem(data), 4096, "x").await;
        assert!(ext.is_none() && info.is_none());
    }

    #[test]
    fn finds_resolved_files_by_id_then_by_name_and_size() {
        let file = |name: &str, size: u64, id: Option<&str>| reborn_providers::SourceFile {
            name: name.into(),
            path: vec!["Folder".into()],
            size: Some(size),
            source_file_id: id.map(str::to_string),
        };
        let resolved = ResolvedLink {
            provider: "AllDebrid".into(),
            normalized_link: "x".into(),
            source_id: None,
            files: vec![file("b.srt", 10, None), file("a.mkv", 100, Some("7"))],
        };
        let want = |index, name: &str, size, id: Option<&str>| RemoteFileRef {
            index,
            name: name.into(),
            path: vec!["Folder".into()],
            size,
            source_file_id: id.map(str::to_string),
            archive: None,
        };
        // the order changed since it was listed
        assert_eq!(
            find_resolved(&resolved, &want(0, "a.mkv", 100, Some("7")), true),
            Some(1)
        );
        assert_eq!(
            find_resolved(&resolved, &want(1, "b.srt", 10, None), false),
            Some(0)
        );
        // For a batch, don't substitute another link with the same name and size.
        assert_eq!(
            find_resolved(&resolved, &want(0, "a.mkv", 100, Some("8")), true),
            None
        );
        // another size is another file
        assert_eq!(
            find_resolved(&resolved, &want(1, "a.mkv", 99, None), false),
            None
        );
    }

    #[test]
    fn origin_keys_are_stable() {
        let a = RemoteOrigin::AllDebrid {
            link: " https://example.com/file/abc ".into(),
        };
        assert_eq!(a.key(), a.clone().key());
        assert_eq!(a.kind(), "alldebrid");
        let n = RemoteOrigin::Nzb {
            path: "/x/a.nzb".into(),
            sha256: "ff".into(),
        };
        assert_eq!(n.key(), "nzb:ff");
        let json = serde_json::to_string(&n).unwrap();
        assert_eq!(serde_json::from_str::<RemoteOrigin>(&json).unwrap(), n);
    }
}
