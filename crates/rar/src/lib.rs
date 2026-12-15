//! Streaming reader for archives split in volumes, as found in NZBs, links
//! and downloads: RAR 4/5 sets whose members are **stored** (not compressed),
//! optionally encrypted with AES-256 (RAR 5, headers included), single ZIP
//! archives with stored members, and plain `.001`, `.002`… splits.
//!
//! Volumes are [`ByteSource`]s, so the bytes never touch the disk: each
//! member is exposed as another [`ByteSource`] that maps offsets to the
//! volumes and decrypts on the fly. Reads can start at any offset.
//!
//! Written for Reborn from RARLAB's public technote; no UnRAR code is used
//! (its licence is not GPL-compatible) and nothing is decompressed: a
//! compressed member is listed but cannot be opened.

mod crypto;
mod naming;
mod rar4;
mod rar5;
mod read;
mod source;
#[cfg(test)]
mod tests;
#[cfg(any(test, feature = "test-writer"))]
pub mod writer;
mod zip;

use bytes::Bytes;
use reborn_providers::{ByteSource, SourceError};
use std::sync::Arc;

pub use naming::{SetKind, VolumeSet, group_volumes, is_volume_name};
pub use source::MemberSource;

/// Why a set of volumes cannot be read.
#[derive(Debug, thiserror::Error)]
pub enum RarError {
    /// The archive is encrypted and no password was given.
    #[error("the archive needs a password")]
    NeedsPassword,
    #[error("wrong archive password")]
    WrongPassword,
    /// A volume of the set is missing (or out of order).
    #[error("a volume of the set is missing")]
    MissingVolume,
    /// Valid, but not readable without decompressing or decrypting what this
    /// reader does not handle (RAR 4 encryption, self-extracting…).
    #[error("unsupported archive: {0}")]
    Unsupported(String),
    #[error("damaged archive: {0}")]
    Corrupt(String),
    #[error(transparent)]
    Source(#[from] SourceError),
}

impl RarError {
    /// Short stable code for the UI.
    pub fn code(&self) -> &'static str {
        match self {
            Self::NeedsPassword => "rar_password_needed",
            Self::WrongPassword => "rar_wrong_password",
            Self::MissingVolume => "rar_volume_missing",
            Self::Unsupported(_) => "rar_unsupported",
            Self::Corrupt(_) => "rar_corrupt",
            Self::Source(_) => "rar_source",
        }
    }
}

/// One volume of a set: where its bytes are and how long it is.
#[derive(Clone)]
pub struct Volume {
    pub source: Arc<dyn ByteSource>,
    pub size: u64,
    /// The first bytes of the volume, if already at hand (saves a read).
    pub head: Option<Bytes>,
}

impl Volume {
    pub fn new(source: Arc<dyn ByteSource>, size: u64) -> Self {
        Self {
            source,
            size,
            head: None,
        }
    }
}

/// A piece of a member's (packed) data inside one volume.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Part {
    pub vol: usize,
    pub offset: u64,
    pub len: u64,
}

/// A file inside a set of volumes.
#[derive(Clone, Debug)]
pub struct Member {
    /// Path inside the archive, `/`-separated (untrusted text).
    pub name: String,
    /// Size of the file once extracted.
    pub size: u64,
    /// Stored without compression: only these can be opened.
    pub stored: bool,
    pub encrypted: bool,
    pub(crate) parts: Vec<Part>,
    /// Key and IV of the data, when encrypted.
    pub(crate) crypt: Option<([u8; 32], [u8; 16])>,
}

impl Member {
    /// Last component of [`Self::name`].
    pub fn file_name(&self) -> &str {
        self.name.rsplit('/').next().unwrap_or(&self.name)
    }

    /// Folders of [`Self::name`] (empty components dropped).
    pub fn folders(&self) -> Vec<String> {
        let mut parts: Vec<String> = self
            .name
            .split('/')
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect();
        parts.pop();
        parts
    }
}

/// What a set of volumes holds.
#[derive(Clone)]
pub struct Archive {
    pub kind: SetKind,
    pub members: Vec<Member>,
    volumes: Arc<Vec<Volume>>,
}

impl Archive {
    /// Reads the headers of `volumes` (in order). For [`SetKind::Split`] the
    /// volumes are simply joined into one member named `joined_name`.
    pub async fn open(
        kind: SetKind,
        mut volumes: Vec<Volume>,
        password: Option<&str>,
        joined_name: &str,
    ) -> Result<Self, RarError> {
        if volumes.is_empty() {
            return Err(RarError::MissingVolume);
        }
        let password = password.filter(|p| !p.is_empty());
        let members = match kind {
            SetKind::Split => vec![Member {
                name: joined_name.to_string(),
                size: volumes.iter().map(|v| v.size).sum(),
                stored: true,
                encrypted: false,
                parts: volumes
                    .iter()
                    .enumerate()
                    .map(|(vol, v)| Part {
                        vol,
                        offset: 0,
                        len: v.size,
                    })
                    .collect(),
                crypt: None,
            }],
            SetKind::Rar => {
                if volumes[0].head.is_none() {
                    let head = read::read_at(&volumes[0], 0, read::WINDOW).await?;
                    volumes[0].head = Some(head);
                }
                let head = volumes[0].head.clone().unwrap_or_default();
                if head.starts_with(rar5::SIGNATURE) {
                    rar5::list(&volumes, password).await?
                } else if head.starts_with(rar4::SIGNATURE) {
                    rar4::list(&volumes).await?
                } else {
                    return Err(RarError::Unsupported("not a RAR volume".into()));
                }
            }
            SetKind::Zip => match volumes.as_slice() {
                [volume] => zip::list(volume).await?,
                _ => return Err(RarError::Unsupported("split ZIP archive".into())),
            },
        };
        Ok(Self {
            kind,
            members,
            volumes: Arc::new(volumes),
        })
    }

    /// The bytes of member `i`, as a source that reads from the volumes.
    pub fn source(&self, i: usize) -> Result<MemberSource, RarError> {
        let m = self
            .members
            .get(i)
            .ok_or_else(|| RarError::Corrupt("no such member".into()))?;
        if !m.stored {
            return Err(RarError::Unsupported("compressed member".into()));
        }
        Ok(MemberSource::new(Arc::clone(&self.volumes), m))
    }
}
