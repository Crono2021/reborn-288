//! Remote origins of the «Subir» tab: an AllDebrid link or an NZB file.
//!
//! Their files are listed (container headers read in streaming, bounded
//! RAM, never written to disk) so the renamer can identify them, and later
//! streamed straight to Usenet like «Colaborar» jobs. Nothing is downloaded
//! to disk.

use crate::nzb_source::{NzbByteSource, NzbFetch};
use crate::runner::{WorkerContext, WorkerError};
use futures::StreamExt;
use reborn_media::MediaProbeInfo;
use reborn_media::probe::{self, StreamProbe};
use reborn_nntp::NntpConfig;
use reborn_nzb::Nzb;
use reborn_provider_alldebrid::AllDebridProvider;
use reborn_providers::{ByteSource, ResolvedLink, SourceError, SourceProvider};
use serde::{Deserialize, Serialize};
use sha2::Digest;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

/// Bytes read from the start of a video to find its container headers.
const MAX_PROBE_BYTES: u64 = 16 * 1024 * 1024;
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

/// Where the files of a remote «Subir» upload come from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RemoteOrigin {
    /// A hoster link or magnet unlocked with the AllDebrid account.
    AllDebrid { link: String },
    /// An NZB file on this computer, downloaded from the Usenet download
    /// account. `sha256` pins its content: a changed NZB is another job.
    Nzb { path: PathBuf, sha256: String },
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
            Self::Nzb { sha256, .. } => format!("nzb:{sha256}"),
        }
    }

    /// `alldebrid` or `nzb` (shown as a badge in the UI).
    pub fn kind(&self) -> &'static str {
        match self {
            Self::AllDebrid { .. } => "alldebrid",
            Self::Nzb { .. } => "nzb",
        }
    }

    fn is_nzb(&self) -> bool {
        matches!(self, Self::Nzb { .. })
    }
}

/// One file of a remote origin, as listed when it was added.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteFileRef {
    /// Position in the resolved link (AllDebrid) or in the NZB's `<file>`s.
    pub index: usize,
    /// Original name (untrusted text, never used as a local path).
    pub name: String,
    /// Folders inside the link (torrent folders), untrusted.
    #[serde(default)]
    pub path: Vec<String>,
    pub size: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_file_id: Option<String>,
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
    /// Compressed or split archives (`.rar`, `.001`, `.7z`…) left out:
    /// they cannot be uploaded as a single video yet.
    pub archives: usize,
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
    if let Ok(opened) = source.open_range(0, cap).await
        && opened.start_offset == 0
    {
        let mut stream = opened.stream;
        while let Some(Ok(chunk)) = stream.next().await {
            let take = (cap - read).min(chunk.len() as u64) as usize;
            let chunk = &chunk[..take];
            if head.len() < MP4_HEAD_BYTES {
                let room = MP4_HEAD_BYTES - head.len();
                head.extend_from_slice(&chunk[..room.min(chunk.len())]);
            }
            probe.push(chunk);
            read += take as u64;
            if probe.is_done() || read >= cap {
                break;
            }
        }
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
pub(crate) enum RemoteSources {
    /// AllDebrid: `map[i]` is the resolved file of job file `i`; download
    /// links are unlocked again on every open (they expire).
    AllDebrid {
        provider: AllDebridProvider,
        resolved: ResolvedLink,
        map: Vec<usize>,
    },
    Nzb(Vec<Arc<dyn ByteSource>>),
}

impl RemoteSources {
    pub(crate) async fn open(&self, i: usize) -> Result<Arc<dyn ByteSource>, SourceError> {
        match self {
            Self::AllDebrid {
                provider,
                resolved,
                map,
            } => Ok(Arc::from(provider.open_file(resolved, map[i]).await?)),
            Self::Nzb(sources) => Ok(Arc::clone(&sources[i])),
        }
    }
}

/// The resolved file that is `want`: by provider id, else by name, folders
/// and size (the order of a link may change between resolutions).
fn find_resolved(resolved: &ResolvedLink, want: &RemoteFileRef) -> Option<usize> {
    let same_size = |s: Option<u64>| s.is_none_or(|s| s == want.size);
    if let Some(id) = &want.source_file_id
        && let Some(i) = resolved
            .files
            .iter()
            .position(|f| f.source_file_id.as_ref() == Some(id) && same_size(f.size))
    {
        return Some(i);
    }
    resolved
        .files
        .iter()
        .position(|f| f.name == want.name && f.path == want.path && same_size(f.size))
}

impl WorkerContext {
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

    /// Lists the videos and subtitles of an AllDebrid link and reads their
    /// container headers in streaming.
    pub async fn list_remote_link(&self, link: &str) -> Result<RemoteListing, WorkerError> {
        let link = link.trim();
        if reborn_provider_alldebrid::normalize_link(link).is_none()
            || crate::runner::is_nzb_index_link(link)
        {
            return Err(WorkerError::Other("unsupported_link".into()));
        }
        let provider = self.alldebrid()?;
        let resolved = self
            .with_retries(LIST_ATTEMPTS, || provider.resolve(link))
            .await?;
        let mut files = Vec::new();
        let mut archives = 0;
        for (i, f) in resolved.files.iter().enumerate().take(MAX_REMOTE_FILES) {
            if !clean_name(&f.name) {
                continue;
            }
            let class = classify(&f.name);
            match class {
                FileClass::Archive => {
                    archives += 1;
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
                continue;
            }
            files.push(RemoteListedFile {
                file,
                sniffed_ext,
                media,
            });
        }
        Ok(RemoteListing {
            origin: RemoteOrigin::AllDebrid { link: link.into() },
            files,
            archives,
        })
    }

    /// Lists the videos and subtitles of an NZB file on this computer, with
    /// their real names (read from the first article) and headers.
    pub async fn list_remote_nzb(&self, path: &Path) -> Result<RemoteListing, WorkerError> {
        let (nzb, sha256) = read_nzb(path)?;
        let (nntp, fallbacks) = self.download_nntp()?;
        let mut files = Vec::new();
        let mut archives = 0;
        for (i, file) in nzb.files.into_iter().enumerate().take(MAX_REMOTE_FILES) {
            // Skip what the subject already says is not media, without
            // touching Usenet.
            match classify(reborn_nzb::published_file_name(&file.subject)) {
                FileClass::Archive => {
                    archives += 1;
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
                    archives += 1;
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
                continue;
            }
            files.push(RemoteListedFile {
                file: RemoteFileRef {
                    index: i,
                    name,
                    path: Vec::new(),
                    size,
                    source_file_id: None,
                },
                sniffed_ext,
                media,
            });
        }
        Ok(RemoteListing {
            origin: RemoteOrigin::Nzb {
                path: path.to_path_buf(),
                sha256,
            },
            files,
            archives,
        })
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
            RemoteOrigin::AllDebrid { link } => {
                let provider = self.alldebrid()?;
                let resolved = self
                    .with_retries(max_attempts, || provider.resolve(link))
                    .await?;
                let map = wanted
                    .iter()
                    .map(|w| find_resolved(&resolved, w).ok_or_else(missing))
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(RemoteSources::AllDebrid {
                    provider,
                    resolved,
                    map,
                })
            }
            RemoteOrigin::Nzb { path, sha256 } => {
                let (nzb, actual) = read_nzb(path)?;
                if &actual != sha256 {
                    return Err(WorkerError::Other("nzb_changed".into()));
                }
                let (nntp, fallbacks) = self.download_nntp()?;
                let mut sources: Vec<Arc<dyn ByteSource>> = Vec::with_capacity(wanted.len());
                for w in wanted {
                    let file = nzb.files.get(w.index).ok_or_else(missing)?;
                    let (source, size, name) = self
                        .with_retries(max_attempts, || {
                            NzbByteSource::inspect_with_fallbacks(
                                nntp.clone(),
                                fallbacks.clone(),
                                file.clone(),
                            )
                        })
                        .await?;
                    if size != w.size || name != w.name {
                        return Err(missing());
                    }
                    sources.push(Arc::new(source.with_fetch(fetch.clone())));
                }
                Ok(RemoteSources::Nzb(sources))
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
        };
        // the order changed since it was listed
        assert_eq!(
            find_resolved(&resolved, &want(0, "a.mkv", 100, Some("7"))),
            Some(1)
        );
        assert_eq!(
            find_resolved(&resolved, &want(1, "b.srt", 10, None)),
            Some(0)
        );
        // another size is another file
        assert_eq!(find_resolved(&resolved, &want(1, "a.mkv", 99, None)), None);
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
