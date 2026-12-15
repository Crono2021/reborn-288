//! Reading byte ranges of a volume.

use bytes::{Bytes, BytesMut};
use futures::stream::{self, BoxStream, StreamExt};
use reborn_providers::{ByteSource, SourceError};
use std::sync::Arc;

use crate::{RarError, Volume};

/// Bytes a source that ignores ranges may make us skip to reach an offset.
const MAX_SKIP: u64 = 64 * 1024 * 1024;

/// Exactly `end - start` bytes of `source` from `start`, or an error.
pub(crate) async fn exact(
    source: Arc<dyn ByteSource>,
    start: u64,
    end: u64,
) -> Result<BoxStream<'static, Result<Bytes, SourceError>>, SourceError> {
    let opened = source.open_range(start, end).await?;
    let skip = start
        .checked_sub(opened.start_offset)
        .ok_or_else(|| SourceError::Unexpected("source started past the offset".into()))?;
    if skip > MAX_SKIP {
        return Err(SourceError::Unexpected(
            "source cannot read from an offset".into(),
        ));
    }
    let want = end - start;
    struct St {
        inner: BoxStream<'static, Result<Bytes, SourceError>>,
        skip: u64,
        left: u64,
    }
    let st = St {
        inner: opened.stream,
        skip,
        left: want,
    };
    Ok(stream::unfold(st, |mut st| async move {
        loop {
            if st.left == 0 {
                return None;
            }
            match st.inner.next().await {
                Some(Ok(mut chunk)) => {
                    if st.skip > 0 {
                        let n = st.skip.min(chunk.len() as u64);
                        st.skip -= n;
                        chunk = chunk.slice(n as usize..);
                    }
                    if chunk.is_empty() {
                        continue;
                    }
                    let n = st.left.min(chunk.len() as u64);
                    st.left -= n;
                    return Some((Ok(chunk.slice(..n as usize)), st));
                }
                Some(Err(e)) => {
                    st.left = 0;
                    return Some((Err(e), st));
                }
                None => {
                    st.left = 0;
                    return Some((
                        Err(SourceError::Unexpected("volume ended early".into())),
                        st,
                    ));
                }
            }
        }
    })
    .boxed())
}

/// Up to `len` bytes of `vol` at `offset` (fewer at the end of the volume).
pub(crate) async fn read_at(vol: &Volume, offset: u64, len: u64) -> Result<Bytes, RarError> {
    let end = offset.saturating_add(len).min(vol.size);
    if offset >= end {
        return Ok(Bytes::new());
    }
    if let Some(head) = &vol.head
        && end <= head.len() as u64
    {
        return Ok(head.slice(offset as usize..end as usize));
    }
    let mut s = exact(Arc::clone(&vol.source), offset, end).await?;
    let mut out = BytesMut::with_capacity((end - offset) as usize);
    while let Some(chunk) = s.next().await {
        out.extend_from_slice(&chunk?);
    }
    Ok(out.freeze())
}

/// Reads the headers of a volume through a window that grows on demand, so
/// a header costs one read (one article, for an NZB) in most cases.
pub(crate) struct Window<'a> {
    vol: &'a Volume,
    start: u64,
    data: Bytes,
}

/// Bytes read at once when a header is needed.
pub(crate) const WINDOW: u64 = 64 * 1024;

impl<'a> Window<'a> {
    pub fn new(vol: &'a Volume) -> Self {
        Self {
            vol,
            start: 0,
            data: Bytes::new(),
        }
    }

    pub fn volume_size(&self) -> u64 {
        self.vol.size
    }

    /// `len` bytes at `offset`; an error if the volume ends before.
    pub async fn get(&mut self, offset: u64, len: u64) -> Result<Bytes, RarError> {
        let end = offset
            .checked_add(len)
            .filter(|e| *e <= self.vol.size)
            .ok_or_else(|| RarError::Corrupt("header past the end of the volume".into()))?;
        if let Some(head) = &self.vol.head
            && end <= head.len() as u64
        {
            return Ok(head.slice(offset as usize..end as usize));
        }
        let have_end = self.start + self.data.len() as u64;
        if offset < self.start || end > have_end {
            self.start = offset;
            self.data = read_at(self.vol, offset, len.max(WINDOW)).await?;
        }
        let from = (offset - self.start) as usize;
        Ok(self.data.slice(from..from + len as usize))
    }
}
