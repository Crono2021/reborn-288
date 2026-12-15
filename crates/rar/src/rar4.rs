//! RAR 1.5–4.x headers, for stored members without encryption (RAR 4
//! encryption is not supported).

use crate::rar5::Cursor;
use crate::read::Window;
use crate::{Member, Part, RarError, Volume};

pub(crate) const SIGNATURE: &[u8] = b"Rar!\x1a\x07\x00";

const MAIN: u8 = 0x73;
const FILE: u8 = 0x74;
const END: u8 = 0x7b;

fn corrupt(what: &str) -> RarError {
    RarError::Corrupt(what.into())
}

pub(crate) async fn list(volumes: &[Volume]) -> Result<Vec<Member>, RarError> {
    let mut members: Vec<Member> = Vec::new();
    let mut open: Option<usize> = None;
    let mut more_volumes = false;
    for (vi, vol) in volumes.iter().enumerate() {
        let mut w = Window::new(vol);
        if w.get(0, 7).await?[..] != *SIGNATURE {
            return Err(if vi == 0 {
                RarError::Unsupported("not a RAR volume".into())
            } else {
                RarError::MissingVolume
            });
        }
        let mut pos = 7u64;
        more_volumes = false;
        while pos + 7 <= vol.size {
            let base = w.get(pos, 7).await?;
            let crc = u16::from_le_bytes([base[0], base[1]]);
            let kind = base[2];
            let flags = u16::from_le_bytes([base[3], base[4]]);
            let head_size = u64::from(u16::from_le_bytes([base[5], base[6]]));
            if head_size < 7 {
                return Err(corrupt("header size"));
            }
            let h = w.get(pos, head_size).await?;
            if kind != MAIN && (crc32fast::hash(&h[2..]) & 0xffff) as u16 != crc {
                return Err(corrupt("header checksum"));
            }
            let mut c = Cursor::new(&h[7..]);
            let add = if flags & 0x8000 != 0 {
                u64::from(c.u32()?)
            } else {
                0
            };
            let data_pos = pos + head_size;
            match kind {
                MAIN => {
                    if flags & 0x0080 != 0 {
                        return Err(RarError::Unsupported("RAR 4 encrypted headers".into()));
                    }
                }
                FILE => {
                    let mut c = Cursor::new(&h[7..]);
                    let mut packed = u64::from(c.u32()?);
                    let mut size = u64::from(c.u32()?);
                    let _host = c.u8()?;
                    let _crc = c.u32()?;
                    let _time = c.u32()?;
                    let _ver = c.u8()?;
                    let method = c.u8()?;
                    let name_len = usize::from(u16::from_le_bytes(c.bytes(2)?.try_into().unwrap()));
                    let _attr = c.u32()?;
                    if flags & 0x100 != 0 {
                        packed |= u64::from(c.u32()?) << 32;
                        size |= u64::from(c.u32()?) << 32;
                    }
                    let raw = c.bytes(name_len)?;
                    // Unicode names: an ASCII form, a zero byte, then RAR's own
                    // encoding; the ASCII form is enough for us.
                    let raw = raw.split(|b| *b == 0).next().unwrap_or(raw);
                    let name = String::from_utf8_lossy(raw).replace('\\', "/");
                    let part = Part {
                        vol: vi,
                        offset: data_pos,
                        len: packed,
                    };
                    if flags & 0x01 != 0 {
                        let i = open.ok_or(RarError::MissingVolume)?;
                        if members[i].name != name {
                            return Err(RarError::MissingVolume);
                        }
                        members[i].parts.push(part);
                    } else {
                        if open.is_some() {
                            return Err(RarError::MissingVolume);
                        }
                        if flags & 0xe0 == 0xe0 {
                            pos = data_pos + packed;
                            continue;
                        }
                        if flags & 0x04 != 0 {
                            return Err(RarError::Unsupported("RAR 4 encryption".into()));
                        }
                        members.push(Member {
                            name,
                            size,
                            stored: method == 0x30,
                            encrypted: false,
                            parts: vec![part],
                            crypt: None,
                        });
                    }
                    open = (flags & 0x02 != 0).then(|| members.len() - 1);
                    if open.is_some() {
                        // goes on in the next volume: only the end header follows
                        break;
                    }
                    pos = data_pos + packed;
                    continue;
                }
                END => {
                    more_volumes = flags & 0x0001 != 0;
                    break;
                }
                _ => {}
            }
            pos = data_pos + add;
        }
    }
    if open.is_some() || more_volumes {
        return Err(RarError::MissingVolume);
    }
    for m in &members {
        let packed: u64 = m.parts.iter().map(|p| p.len).sum();
        if m.stored && packed != m.size {
            return Err(corrupt("member size"));
        }
    }
    Ok(members)
}
