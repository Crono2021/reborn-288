//! RAR 5 headers (RARLAB technote, "RAR 5.0 archive format").

use crate::crypto::{self, Cbc, Derived, Params};
use crate::read::Window;
use crate::{Member, Part, RarError, Volume};

pub(crate) const SIGNATURE: &[u8] = b"Rar!\x1a\x07\x01\x00";

/// Largest header accepted (the format allows 2 MB).
const MAX_HEADER: u64 = 2 * 1024 * 1024;

const HEAD_MAIN: u64 = 1;
const HEAD_FILE: u64 = 2;
const HEAD_CRYPT: u64 = 4;
const HEAD_END: u64 = 5;

const HFL_EXTRA: u64 = 0x01;
const HFL_DATA: u64 = 0x02;
const HFL_SPLIT_BEFORE: u64 = 0x08;
const HFL_SPLIT_AFTER: u64 = 0x10;

pub(crate) struct Cursor<'a> {
    b: &'a [u8],
    i: usize,
}

fn corrupt(what: &str) -> RarError {
    RarError::Corrupt(what.into())
}

impl<'a> Cursor<'a> {
    pub fn new(b: &'a [u8]) -> Self {
        Self { b, i: 0 }
    }

    pub fn vint(&mut self) -> Result<u64, RarError> {
        let mut v = 0u64;
        for shift in (0..70).step_by(7) {
            let c = *self.b.get(self.i).ok_or_else(|| corrupt("short header"))?;
            self.i += 1;
            v |= u64::from(c & 0x7f)
                .checked_shl(shift)
                .ok_or_else(|| corrupt("number"))?;
            if c & 0x80 == 0 {
                return Ok(v);
            }
        }
        Err(corrupt("number"))
    }

    pub fn bytes(&mut self, n: usize) -> Result<&'a [u8], RarError> {
        let end = self.i.checked_add(n).filter(|e| *e <= self.b.len());
        let end = end.ok_or_else(|| corrupt("short header"))?;
        let s = &self.b[self.i..end];
        self.i = end;
        Ok(s)
    }

    pub fn u8(&mut self) -> Result<u8, RarError> {
        Ok(self.bytes(1)?[0])
    }

    pub fn u32(&mut self) -> Result<u32, RarError> {
        Ok(u32::from_le_bytes(self.bytes(4)?.try_into().unwrap()))
    }

    pub fn pos(&self) -> usize {
        self.i
    }
}

/// Keys already derived: the same salt is used by every volume.
#[derive(Default)]
struct Keys(Vec<(Params, Derived)>);

impl Keys {
    fn get(&mut self, password: Option<&str>, p: &Params) -> Result<[u8; 32], RarError> {
        let password = password.ok_or(RarError::NeedsPassword)?;
        if let Some((_, d)) = self
            .0
            .iter()
            .find(|(q, _)| q.salt == p.salt && q.kdf_log == p.kdf_log)
        {
            return if d.matches(p) {
                Ok(d.key)
            } else {
                Err(RarError::WrongPassword)
            };
        }
        let d = crypto::derive(password, p)?;
        if !d.matches(p) {
            return Err(RarError::WrongPassword);
        }
        let key = d.key;
        self.0.push((p.clone(), d));
        Ok(key)
    }
}

/// A header: its bytes (CRC checked) and where the next thing starts.
struct Header {
    bytes: Vec<u8>,
    end: u64,
}

async fn read_header(
    w: &mut Window<'_>,
    pos: u64,
    key: Option<&[u8; 32]>,
) -> Result<Header, RarError> {
    let (bytes, end) = match key {
        None => {
            let start = w.get(pos, 7.min(w.volume_size() - pos)).await?;
            let mut c = Cursor::new(&start[4..]);
            let size = c.vint()?;
            if size == 0 || size > MAX_HEADER {
                return Err(corrupt("header size"));
            }
            let total = 4 + c.pos() as u64 + size;
            (w.get(pos, total).await?.to_vec(), pos + total)
        }
        Some(key) => {
            let iv: [u8; 16] = w.get(pos, 16).await?[..].try_into().unwrap();
            let mut first = w.get(pos + 16, 16).await?.to_vec();
            Cbc::new(key, iv).decrypt(&mut first);
            let mut c = Cursor::new(&first[4..]);
            let size = c.vint()?;
            if size == 0 || size > MAX_HEADER {
                return Err(RarError::WrongPassword);
            }
            let total = 4 + c.pos() as u64 + size;
            let padded = total.div_ceil(16) * 16;
            let mut all = w.get(pos + 16, padded).await?.to_vec();
            Cbc::new(key, iv).decrypt(&mut all);
            all.truncate(total as usize);
            (all, pos + 16 + padded)
        }
    };
    let crc = u32::from_le_bytes(bytes[..4].try_into().unwrap());
    if crc32fast::hash(&bytes[4..]) != crc {
        // with encrypted headers a wrong key shows up here
        return Err(if key.is_some() {
            RarError::WrongPassword
        } else {
            corrupt("header checksum")
        });
    }
    Ok(Header { bytes, end })
}

fn crypt_params(c: &mut Cursor<'_>, with_iv: bool) -> Result<(Params, [u8; 16]), RarError> {
    let version = c.vint()?;
    if version != 0 {
        return Err(RarError::Unsupported("encryption version".into()));
    }
    let flags = c.vint()?;
    let kdf_log = c.u8()?;
    let salt: [u8; 16] = c.bytes(16)?.try_into().unwrap();
    let iv: [u8; 16] = if with_iv {
        c.bytes(16)?.try_into().unwrap()
    } else {
        [0; 16]
    };
    let check = if flags & 1 != 0 {
        Some(c.bytes(12)?.try_into().unwrap())
    } else {
        None
    };
    Ok((
        Params {
            kdf_log,
            salt,
            check,
        },
        iv,
    ))
}

pub(crate) async fn list(
    volumes: &[Volume],
    password: Option<&str>,
) -> Result<Vec<Member>, RarError> {
    let mut keys = Keys::default();
    let mut members: Vec<Member> = Vec::new();
    // member whose data goes on in the next volume
    let mut open: Option<usize> = None;
    let mut more_volumes = false;
    for (vi, vol) in volumes.iter().enumerate() {
        let mut w = Window::new(vol);
        if w.get(0, 8).await?[..] != *SIGNATURE {
            return Err(if vi == 0 {
                RarError::Unsupported("not a RAR 5 volume".into())
            } else {
                RarError::MissingVolume
            });
        }
        let mut pos = 8u64;
        let mut hkey: Option<[u8; 32]> = None;
        more_volumes = false;
        while pos < vol.size {
            let h = read_header(&mut w, pos, hkey.as_ref()).await?;
            let mut c = Cursor::new(&h.bytes[4..]);
            let _size = c.vint()?;
            let kind = c.vint()?;
            let flags = c.vint()?;
            let extra = if flags & HFL_EXTRA != 0 { c.vint()? } else { 0 };
            let data = if flags & HFL_DATA != 0 { c.vint()? } else { 0 };
            let data_pos = h.end;
            match kind {
                HEAD_CRYPT => {
                    if hkey.is_some() {
                        return Err(corrupt("second encryption header"));
                    }
                    let (p, _) = crypt_params(&mut c, false)?;
                    hkey = Some(keys.get(password, &p)?);
                }
                HEAD_MAIN => {
                    let aflags = c.vint()?;
                    let number = if aflags & 0x2 != 0 { c.vint()? } else { 0 };
                    if number != vi as u64 {
                        return Err(RarError::MissingVolume);
                    }
                }
                HEAD_FILE => {
                    let extra_start = h.bytes.len().checked_sub(extra as usize);
                    let extra_start = extra_start.ok_or_else(|| corrupt("extra area"))?;
                    let ff = c.vint()?;
                    let size = c.vint()?;
                    let _attributes = c.vint()?;
                    if ff & 0x2 != 0 {
                        c.u32()?;
                    }
                    if ff & 0x4 != 0 {
                        c.u32()?;
                    }
                    let comp = c.vint()?;
                    let _host = c.vint()?;
                    let name_len = c.vint()? as usize;
                    let name = String::from_utf8_lossy(c.bytes(name_len)?).into_owned();
                    let part = Part {
                        vol: vi,
                        offset: data_pos,
                        len: data,
                    };
                    if flags & HFL_SPLIT_BEFORE != 0 {
                        let i = open.ok_or(RarError::MissingVolume)?;
                        if members[i].name != name {
                            return Err(RarError::MissingVolume);
                        }
                        members[i].parts.push(part);
                    } else {
                        if open.is_some() {
                            return Err(RarError::MissingVolume);
                        }
                        if ff & 0x1 != 0 {
                            // a folder
                            pos = data_pos + data;
                            continue;
                        }
                        if ff & 0x8 != 0 {
                            return Err(RarError::Unsupported("unknown file size".into()));
                        }
                        let mut crypt = None;
                        let mut ec = Cursor::new(&h.bytes[extra_start..]);
                        while ec.pos() < h.bytes.len() - extra_start {
                            let rsize = ec.vint()? as usize;
                            let rstart = ec.pos();
                            let rtype = ec.vint()?;
                            if rtype == 0x01 {
                                let (p, iv) = crypt_params(&mut ec, true)?;
                                crypt = Some((keys.get(password, &p)?, iv));
                            }
                            let skip = (rstart + rsize).checked_sub(ec.pos());
                            ec.bytes(skip.ok_or_else(|| corrupt("extra record"))?)?;
                        }
                        members.push(Member {
                            name,
                            size,
                            stored: (comp >> 7) & 7 == 0,
                            encrypted: crypt.is_some(),
                            parts: vec![part],
                            crypt,
                        });
                    }
                    open = (flags & HFL_SPLIT_AFTER != 0).then(|| members.len() - 1);
                    if open.is_some() {
                        // the data runs to the end of the volume (only the end
                        // header follows): reading it would cost a read per
                        // volume, far into each one
                        break;
                    }
                }
                HEAD_END => {
                    let eflags = c.vint()?;
                    more_volumes = eflags & 1 != 0;
                    break;
                }
                _ => {}
            }
            pos = data_pos
                .checked_add(data)
                .ok_or_else(|| corrupt("data size"))?;
        }
    }
    if open.is_some() || more_volumes {
        return Err(RarError::MissingVolume);
    }
    for m in &members {
        let packed: u64 = m.parts.iter().map(|p| p.len).sum();
        let ok = if m.encrypted {
            packed.is_multiple_of(16) && packed >= m.size
        } else {
            packed >= m.size
        };
        if m.stored && !ok {
            return Err(corrupt("member size"));
        }
    }
    Ok(members)
}
