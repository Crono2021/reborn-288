//! Bounded reader for stored members in a single ZIP or ZIP64 archive.

use crate::{Member, Part, RarError, Volume, read};
use bytes::Bytes;
use futures::{StreamExt, TryStreamExt, stream};
use std::collections::HashSet;

// ZIP APPNOTE sections 4.3 and 4.5.3.
const LOCAL_HEADER: u32 = 0x0403_4b50;
const CENTRAL_HEADER: u32 = 0x0201_4b50;
const EOCD: u32 = 0x0605_4b50;
const ZIP64_EOCD: u32 = 0x0606_4b50;
const ZIP64_LOCATOR: u32 = 0x0706_4b50;
const EOCD_LEN: usize = 22;
const ZIP64_LOCATOR_LEN: usize = 20;
const LOCAL_LEN: usize = 30;
const CENTRAL_LEN: usize = 46;
const MAX_DIRECTORY: u64 = 16 * 1024 * 1024;
const MAX_ENTRIES: u64 = 10_000;
const MAX_HEADER_READS: usize = 8;
const ZIP64_SENTINEL: u64 = u32::MAX as u64;
const ENCRYPTED: u16 = (1 << 0) | (1 << 6) | (1 << 13);
const UNSUPPORTED: u16 = ENCRYPTED | (1 << 5);

fn u16_at(data: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes(data[offset..offset + 2].try_into().unwrap())
}

fn u32_at(data: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(data[offset..offset + 4].try_into().unwrap())
}

fn u64_at(data: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes(data[offset..offset + 8].try_into().unwrap())
}

fn corrupt() -> RarError {
    RarError::Corrupt("invalid ZIP directory or member".into())
}

fn split_archive() -> RarError {
    RarError::Unsupported("split ZIP archive".into())
}

struct Directory {
    offset: u64,
    size: u64,
    count: u64,
}

async fn directory(vol: &Volume) -> Result<Directory, RarError> {
    let tail_len = vol
        .size
        .min((EOCD_LEN + u16::MAX as usize + ZIP64_LOCATOR_LEN) as u64);
    let tail_start = vol.size - tail_len;
    let tail = read::read_at(vol, tail_start, tail_len).await?;
    let eocd_pos = (0..=tail.len().checked_sub(EOCD_LEN).ok_or_else(corrupt)?)
        .rev()
        .find(|&p| {
            u32_at(&tail, p) == EOCD
                && p + EOCD_LEN + usize::from(u16_at(&tail, p + 20)) == tail.len()
        })
        .ok_or_else(corrupt)?;
    let eocd = &tail[eocd_pos..];
    let eocd_offset = tail_start + eocd_pos as u64;
    if u16_at(eocd, 4) != 0 || u16_at(eocd, 6) != 0 || u16_at(eocd, 8) != u16_at(eocd, 10) {
        return Err(split_archive());
    }

    let locator = eocd_pos
        .checked_sub(ZIP64_LOCATOR_LEN)
        .map(|p| &tail[p..eocd_pos])
        .filter(|data| u32_at(data, 0) == ZIP64_LOCATOR);
    let (dir, end_limit) = match locator {
        Some(locator) => {
            if u32_at(locator, 4) != 0 || u32_at(locator, 16) != 1 {
                return Err(split_archive());
            }
            let offset = u64_at(locator, 8);
            let locator_offset = eocd_offset - ZIP64_LOCATOR_LEN as u64;
            if locator_offset.checked_sub(offset).is_none_or(|n| n < 56) {
                return Err(corrupt());
            }
            let header = read::read_at(vol, offset, 56).await?;
            if header.len() != 56 || u32_at(&header, 0) != ZIP64_EOCD {
                return Err(corrupt());
            }
            let length = u64_at(&header, 4);
            if length < 44 || length != locator_offset - offset - 12 {
                return Err(corrupt());
            }
            if u32_at(&header, 16) != 0
                || u32_at(&header, 20) != 0
                || u64_at(&header, 24) != u64_at(&header, 32)
            {
                return Err(split_archive());
            }
            (
                Directory {
                    offset: u64_at(&header, 48),
                    size: u64_at(&header, 40),
                    count: u64_at(&header, 32),
                },
                offset,
            )
        }
        None => (
            Directory {
                offset: u64::from(u32_at(eocd, 16)),
                size: u64::from(u32_at(eocd, 12)),
                count: u64::from(u16_at(eocd, 10)),
            },
            eocd_offset,
        ),
    };
    if dir.count > MAX_ENTRIES
        || dir.size > MAX_DIRECTORY
        || dir.size < dir.count * CENTRAL_LEN as u64
        || dir.offset > end_limit
        || dir.size > end_limit - dir.offset
    {
        return Err(corrupt());
    }
    Ok(dir)
}

struct Entry {
    name: String,
    raw_name: Bytes,
    flags: u16,
    method: u16,
    size: u64,
    packed: u64,
    offset: u64,
}

/// The ZIP64 extra values appear in the order of the sentinel fields in the
/// central entry. Read from the extra record itself, independently of any
/// following record or entry.
fn zip64_value(field: u64, extra: &mut &[u8]) -> Result<u64, RarError> {
    if field != ZIP64_SENTINEL {
        return Ok(field);
    }
    let (value, rest) = extra.split_at_checked(8).ok_or_else(corrupt)?;
    *extra = rest;
    Ok(u64_at(value, 0))
}

fn zip64_extra(mut extra: &[u8]) -> Result<&[u8], RarError> {
    while !extra.is_empty() {
        let (header, rest) = extra.split_at_checked(4).ok_or_else(corrupt)?;
        let (payload, remaining) = rest
            .split_at_checked(usize::from(u16_at(header, 2)))
            .ok_or_else(corrupt)?;
        if u16_at(header, 0) == 1 {
            return Ok(payload);
        }
        extra = remaining;
    }
    Err(corrupt())
}

fn entries(data: &Bytes, count: u64) -> Result<Vec<Entry>, RarError> {
    let mut out = Vec::new();
    let mut seen_names = HashSet::new();
    let mut pos = 0;
    for _ in 0..count {
        let header = data.get(pos..pos + CENTRAL_LEN).ok_or_else(corrupt)?;
        if u32_at(header, 0) != CENTRAL_HEADER {
            return Err(corrupt());
        }
        let name_start = pos + CENTRAL_LEN;
        let extra_start = name_start + usize::from(u16_at(header, 28));
        let comment_start = extra_start + usize::from(u16_at(header, 30));
        let end = comment_start + usize::from(u16_at(header, 32));
        if end > data.len() {
            return Err(corrupt());
        }
        pos = end;
        let raw_name = data.slice(name_start..extra_start);
        let name = String::from_utf8_lossy(&raw_name).replace('\\', "/");
        let attrs = u32_at(header, 38);
        let unix_symlink = header[5] == 3 && (attrs >> 16) & 0o170000 == 0o120000;
        if attrs & 0x10 != 0
            || unix_symlink
            || name
                .split('/')
                .any(|p| p.is_empty() || matches!(p, "." | ".."))
            || name.chars().any(|c| c.is_control() || c == ':')
            || !seen_names.insert(name.clone())
        {
            continue;
        }
        let mut size = u64::from(u32_at(header, 24));
        let mut packed = u64::from(u32_at(header, 20));
        let mut offset = u64::from(u32_at(header, 42));
        let disk = u16_at(header, 34);
        if [size, packed, offset].contains(&ZIP64_SENTINEL) || disk == u16::MAX {
            let mut extra = zip64_extra(&data[extra_start..comment_start])?;
            size = zip64_value(size, &mut extra)?;
            packed = zip64_value(packed, &mut extra)?;
            offset = zip64_value(offset, &mut extra)?;
            if disk == u16::MAX && u32_at(extra.get(..4).ok_or_else(corrupt)?, 0) != 0 {
                return Err(split_archive());
            }
        }
        if disk != 0 && disk != u16::MAX {
            return Err(split_archive());
        }
        out.push(Entry {
            name,
            raw_name,
            flags: u16_at(header, 8),
            method: u16_at(header, 10),
            size,
            packed,
            offset,
        });
    }
    Ok(out)
}

async fn member(vol: &Volume, directory_offset: u64, entry: Entry) -> Result<Member, RarError> {
    let stored = entry.method == 0 && entry.flags & UNSUPPORTED == 0;
    let mut parts = Vec::new();
    if stored {
        let header_len = (LOCAL_LEN + entry.raw_name.len()) as u64;
        if entry.packed != entry.size
            || entry.offset > directory_offset
            || header_len > directory_offset - entry.offset
        {
            return Err(corrupt());
        }
        let data = read::read_at(vol, entry.offset, header_len).await?;
        if data.len() as u64 != header_len
            || u32_at(&data, 0) != LOCAL_HEADER
            || u16_at(&data, 6) != entry.flags
            || u16_at(&data, 8) != entry.method
            || usize::from(u16_at(&data, 26)) != entry.raw_name.len()
            || data[LOCAL_LEN..] != entry.raw_name[..]
        {
            return Err(corrupt());
        }
        let offset = (entry.offset + header_len)
            .checked_add(u64::from(u16_at(&data, 28)))
            .ok_or_else(corrupt)?;
        if offset > directory_offset || entry.size > directory_offset - offset {
            return Err(corrupt());
        }
        parts.push(Part {
            vol: 0,
            offset,
            len: entry.size,
        });
    }
    Ok(Member {
        name: entry.name,
        size: entry.size,
        stored,
        encrypted: entry.flags & ENCRYPTED != 0,
        parts,
        crypt: None,
    })
}

pub(crate) async fn list(vol: &Volume) -> Result<Vec<Member>, RarError> {
    let dir = directory(vol).await?;
    let data = read::read_at(vol, dir.offset, dir.size).await?;
    if data.len() as u64 != dir.size {
        return Err(corrupt());
    }
    stream::iter(entries(&data, dir.count)?)
        .map(|entry| member(vol, dir.offset, entry))
        .buffered(MAX_HEADER_READS)
        .try_collect()
        .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Archive, SetKind};
    use async_trait::async_trait;
    use reborn_providers::{ByteSource, OpenedStream, SourceError, Validators};
    use std::sync::Arc;

    const PREFIX: u64 = 66_000_000_000;

    struct SparseZip(Vec<u8>);

    #[async_trait]
    impl ByteSource for SparseZip {
        async fn open(&self, offset: u64) -> Result<OpenedStream, SourceError> {
            self.open_range(offset, PREFIX + self.0.len() as u64).await
        }

        async fn open_range(&self, start: u64, end: u64) -> Result<OpenedStream, SourceError> {
            assert!(end - start < 128 * 1024, "bounded ZIP reads");
            assert!(end <= PREFIX + self.0.len() as u64);
            let mut data = vec![0; (end - start) as usize];
            if end > PREFIX {
                let a = start.max(PREFIX);
                data[(a - start) as usize..]
                    .copy_from_slice(&self.0[(a - PREFIX) as usize..(end - PREFIX) as usize]);
            }
            Ok(OpenedStream {
                stream: stream::iter([Ok(Bytes::from(data))]).boxed(),
                start_offset: start,
                validators: Validators::default(),
                range_supported: true,
                name_hints: Default::default(),
            })
        }
    }

    fn p16(out: &mut Vec<u8>, value: u16) {
        out.extend_from_slice(&value.to_le_bytes());
    }

    fn p32(out: &mut Vec<u8>, value: u32) {
        out.extend_from_slice(&value.to_le_bytes());
    }

    fn p64(out: &mut Vec<u8>, value: u64) {
        out.extend_from_slice(&value.to_le_bytes());
    }

    fn zip64_fixture(offset_extra: &[u8]) -> Volume {
        let name = b"Series/episode.mkv";
        let payload = b"stored video bytes";
        let crc = crc32fast::hash(payload);
        let mut bytes = Vec::new();
        p32(&mut bytes, LOCAL_HEADER);
        p16(&mut bytes, 45);
        p16(&mut bytes, 8);
        bytes.extend([0; 18]);
        p16(&mut bytes, name.len() as u16);
        p16(&mut bytes, 0);
        bytes.extend_from_slice(name);
        bytes.extend_from_slice(payload);
        p32(&mut bytes, 0x0807_4b50);
        p32(&mut bytes, crc);
        p64(&mut bytes, payload.len() as u64);
        p64(&mut bytes, payload.len() as u64);
        let central_offset = bytes.len() as u64 + PREFIX;
        p32(&mut bytes, CENTRAL_HEADER);
        p16(&mut bytes, 45);
        p16(&mut bytes, 45);
        p16(&mut bytes, 8);
        bytes.extend([0; 6]);
        p32(&mut bytes, crc);
        p32(&mut bytes, payload.len() as u32);
        p32(&mut bytes, payload.len() as u32);
        p16(&mut bytes, name.len() as u16);
        p16(&mut bytes, 4 + offset_extra.len() as u16);
        p16(&mut bytes, 0);
        bytes.extend([0; 8]);
        p32(&mut bytes, u32::MAX);
        bytes.extend_from_slice(name);
        p16(&mut bytes, 1);
        p16(&mut bytes, offset_extra.len() as u16);
        bytes.extend_from_slice(offset_extra);
        let zip64_offset = bytes.len() as u64 + PREFIX;
        p32(&mut bytes, ZIP64_EOCD);
        p64(&mut bytes, 44);
        p16(&mut bytes, 45);
        p16(&mut bytes, 45);
        bytes.extend([0; 8]);
        p64(&mut bytes, 1);
        p64(&mut bytes, 1);
        p64(&mut bytes, zip64_offset - central_offset);
        p64(&mut bytes, central_offset);
        p32(&mut bytes, ZIP64_LOCATOR);
        p32(&mut bytes, 0);
        p64(&mut bytes, zip64_offset);
        p32(&mut bytes, 1);
        p32(&mut bytes, EOCD);
        bytes.extend([0; 4]);
        p16(&mut bytes, 1);
        p16(&mut bytes, 1);
        p32(&mut bytes, u32::MAX);
        p32(&mut bytes, u32::MAX);
        p16(&mut bytes, u16::MAX);
        bytes.resize(bytes.len() + usize::from(u16::MAX), 0);
        let size = PREFIX + bytes.len() as u64;
        Volume::new(Arc::new(SparseZip(bytes)), size)
    }

    #[tokio::test]
    async fn stored_zip64_member_at_a_large_offset_with_a_data_descriptor() {
        let archive = Archive::open(
            SetKind::Zip,
            vec![zip64_fixture(&PREFIX.to_le_bytes())],
            None,
            "",
        )
        .await
        .unwrap();
        assert_eq!(archive.members.len(), 1);
        assert_eq!(archive.members[0].name, "Series/episode.mkv");
        assert!(archive.members[0].stored);
        let source = archive.source(0).unwrap();
        let data: Vec<_> = source
            .open_range(7, 12)
            .await
            .unwrap()
            .stream
            .try_collect()
            .await
            .unwrap();
        assert_eq!(data.concat(), b"video");
    }

    #[tokio::test]
    async fn rejects_truncated_zip64_offsets() {
        assert!(matches!(
            Archive::open(SetKind::Zip, vec![zip64_fixture(&[0; 4])], None, "").await,
            Err(RarError::Corrupt(_))
        ));
    }
}
