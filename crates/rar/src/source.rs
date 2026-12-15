//! A member of a set of volumes as a [`ByteSource`].

use async_trait::async_trait;
use bytes::{Bytes, BytesMut};
use futures::stream::{self, BoxStream, StreamExt, TryStreamExt};
use reborn_providers::{ByteSource, NameHints, OpenedStream, SourceError, Validators};
use std::sync::Arc;

use crate::crypto::Cbc;
use crate::read::exact;
use crate::{Member, Part, Volume};

/// The bytes of one (stored) member, read from its volumes on demand and
/// decrypted if needed. Any offset can be opened.
pub struct MemberSource {
    volumes: Arc<Vec<Volume>>,
    parts: Vec<Part>,
    size: u64,
    crypt: Option<([u8; 32], [u8; 16])>,
}

impl MemberSource {
    pub(crate) fn new(volumes: Arc<Vec<Volume>>, m: &Member) -> Self {
        Self {
            volumes,
            parts: m.parts.clone(),
            size: m.size,
            crypt: m.crypt,
        }
    }

    pub fn size(&self) -> u64 {
        self.size
    }

    /// The packed bytes `[from, to)` of the member, across volumes.
    fn packed(&self, from: u64, to: u64) -> BoxStream<'static, Result<Bytes, SourceError>> {
        let mut pieces = Vec::new();
        let mut at = 0u64;
        for p in &self.parts {
            let (lo, hi) = (at, at + p.len);
            at = hi;
            if hi <= from || lo >= to {
                continue;
            }
            let start = from.max(lo) - lo;
            let end = to.min(hi) - lo;
            let vol = &self.volumes[p.vol];
            pieces.push((Arc::clone(&vol.source), p.offset + start, p.offset + end));
        }
        stream::iter(pieces)
            .then(|(source, start, end)| exact(source, start, end))
            .try_flatten()
            .boxed()
    }

    fn packed_len(&self) -> u64 {
        self.parts.iter().map(|p| p.len).sum()
    }
}

/// Decrypts a stream of ciphertext that starts on a block boundary, then
/// drops `skip` bytes and stops after `take`.
struct Decrypting {
    inner: BoxStream<'static, Result<Bytes, SourceError>>,
    cbc: Cbc,
    pending: BytesMut,
    skip: u64,
    take: u64,
}

fn decrypting(d: Decrypting) -> BoxStream<'static, Result<Bytes, SourceError>> {
    stream::unfold(d, |mut d| async move {
        loop {
            if d.take == 0 {
                return None;
            }
            match d.inner.next().await {
                Some(Ok(chunk)) => {
                    d.pending.extend_from_slice(&chunk);
                    let whole = d.pending.len() / 16 * 16;
                    if whole == 0 {
                        continue;
                    }
                    let mut block = d.pending.split_to(whole);
                    d.cbc.decrypt(&mut block);
                    let mut out = block.freeze();
                    if d.skip > 0 {
                        let n = d.skip.min(out.len() as u64);
                        d.skip -= n;
                        out = out.slice(n as usize..);
                    }
                    let n = d.take.min(out.len() as u64);
                    d.take -= n;
                    if n > 0 {
                        return Some((Ok(out.slice(..n as usize)), d));
                    }
                }
                Some(Err(e)) => {
                    d.take = 0;
                    return Some((Err(e), d));
                }
                None => {
                    d.take = 0;
                    return Some((
                        Err(SourceError::Unexpected("encrypted data ended early".into())),
                        d,
                    ));
                }
            }
        }
    })
    .boxed()
}

#[async_trait]
impl ByteSource for MemberSource {
    async fn open(&self, offset: u64) -> Result<OpenedStream, SourceError> {
        self.open_range(offset, self.size).await
    }

    async fn open_range(&self, start: u64, end: u64) -> Result<OpenedStream, SourceError> {
        let end = end.min(self.size);
        if start > end {
            return Err(SourceError::Unexpected("offset past the end".into()));
        }
        let stream = match &self.crypt {
            None => self.packed(start, end),
            Some((key, iv)) => {
                let aligned = start / 16 * 16;
                // CBC: the block before is the IV of the first one we read
                let (from, iv) = if aligned == 0 {
                    (0, *iv)
                } else {
                    (aligned - 16, [0; 16])
                };
                let to = end.div_ceil(16).saturating_mul(16).min(self.packed_len());
                let mut inner = self.packed(from, to);
                let iv = if aligned == 0 {
                    iv
                } else {
                    let mut prev = BytesMut::new();
                    while prev.len() < 16 {
                        match inner.next().await {
                            Some(chunk) => prev.extend_from_slice(&chunk?),
                            None => {
                                return Err(SourceError::Unexpected(
                                    "encrypted data ended early".into(),
                                ));
                            }
                        }
                    }
                    let rest = prev.split_off(16);
                    let iv: [u8; 16] = prev[..].try_into().unwrap();
                    if !rest.is_empty() {
                        inner = stream::once(async move { Ok(rest.freeze()) })
                            .chain(inner)
                            .boxed();
                    }
                    iv
                };
                decrypting(Decrypting {
                    inner,
                    cbc: Cbc::new(key, iv),
                    pending: BytesMut::new(),
                    skip: start - aligned,
                    take: end - start,
                })
            }
        };
        Ok(OpenedStream {
            stream,
            start_offset: start,
            validators: Validators {
                size: Some(self.size),
                ..Default::default()
            },
            range_supported: true,
            name_hints: NameHints::default(),
        })
    }
}
