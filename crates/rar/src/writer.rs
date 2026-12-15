//! Writes small RAR sets with stored members, for tests only (feature
//! `test-writer`). Never used at runtime: Reborn does not create archives.

use crate::crypto::{self, Params};
use crate::rar5;

/// A file to store.
pub struct Entry<'a> {
    pub name: &'a str,
    pub data: &'a [u8],
}

fn vint(mut v: u64, out: &mut Vec<u8>) {
    loop {
        let b = (v & 0x7f) as u8;
        v >>= 7;
        if v == 0 {
            out.push(b);
            return;
        }
        out.push(b | 0x80);
    }
}

struct Crypt {
    key: [u8; 32],
    params: Params,
}

/// RAR 5 volumes. Each volume carries at most `per_volume` bytes of member
/// data. With a password, headers and data are encrypted (AES-256), with
/// 2^`kdf_log` iterations.
pub fn rar5(
    entries: &[Entry<'_>],
    per_volume: usize,
    password: Option<&str>,
    kdf_log: u8,
) -> Vec<Vec<u8>> {
    let crypt = password.map(|pw| {
        let mut params = Params {
            kdf_log,
            salt: *b"reborn-test-salt",
            check: None,
        };
        let d = crypto::derive(pw, &params).unwrap();
        params.check = Some(crypto::check_value(&d));
        Crypt { key: d.key, params }
    });
    // packed data of each member (encrypted and padded when needed)
    let packed: Vec<Vec<u8>> = entries
        .iter()
        .enumerate()
        .map(|(i, e)| {
            let mut d = e.data.to_vec();
            if let Some(c) = &crypt {
                d.resize(d.len().div_ceil(16) * 16, 0);
                crypto::encrypt_cbc(&c.key, iv_of(i), &mut d);
            }
            d
        })
        .collect();
    // (member, start, end) pieces, cut into volumes
    let mut volumes: Vec<Vec<(usize, usize, usize)>> = vec![Vec::new()];
    let mut room = per_volume;
    for (i, p) in packed.iter().enumerate() {
        let mut at = 0;
        loop {
            if room == 0 {
                volumes.push(Vec::new());
                room = per_volume;
            }
            let n = (p.len() - at).min(room);
            volumes.last_mut().unwrap().push((i, at, at + n));
            at += n;
            room -= n;
            if at == p.len() {
                break;
            }
        }
    }
    let multi = volumes.len() > 1;
    let total = volumes.len();
    let mut out = Vec::new();
    let mut header_iv = 0u8;
    for (vi, pieces) in volumes.iter().enumerate() {
        let mut v = rar5::SIGNATURE.to_vec();
        let mut put = |body: Vec<u8>, v: &mut Vec<u8>, crypt: Option<&Crypt>| {
            let mut sized = Vec::new();
            vint(body.len() as u64, &mut sized);
            sized.extend_from_slice(&body);
            let mut h = crc32fast::hash(&sized).to_le_bytes().to_vec();
            h.extend_from_slice(&sized);
            match crypt {
                None => v.extend_from_slice(&h),
                Some(c) => {
                    header_iv += 1;
                    let iv = [header_iv; 16];
                    h.resize(h.len().div_ceil(16) * 16, 0);
                    crypto::encrypt_cbc(&c.key, iv, &mut h);
                    v.extend_from_slice(&iv);
                    v.extend_from_slice(&h);
                }
            }
        };
        if let Some(c) = &crypt {
            let mut b = Vec::new();
            vint(4, &mut b);
            vint(0, &mut b);
            vint(0, &mut b); // version
            vint(1, &mut b); // check present
            b.push(c.params.kdf_log);
            b.extend_from_slice(&c.params.salt);
            b.extend_from_slice(&c.params.check.unwrap());
            put(b, &mut v, None);
        }
        let hc = crypt.as_ref();
        // main header
        let mut b = Vec::new();
        vint(1, &mut b);
        vint(0, &mut b);
        let mut aflags = if multi { 1 } else { 0 };
        if vi > 0 {
            aflags |= 2;
        }
        vint(aflags, &mut b);
        if vi > 0 {
            vint(vi as u64, &mut b);
        }
        put(b, &mut v, hc);
        for &(i, start, end) in pieces {
            let e = &entries[i];
            let mut extra = Vec::new();
            if let Some(c) = &crypt {
                let mut rec = Vec::new();
                vint(1, &mut rec); // encryption record
                vint(0, &mut rec);
                vint(1, &mut rec);
                rec.push(c.params.kdf_log);
                rec.extend_from_slice(&c.params.salt);
                rec.extend_from_slice(&iv_of(i));
                rec.extend_from_slice(&c.params.check.unwrap());
                vint(rec.len() as u64, &mut extra);
                extra.extend_from_slice(&rec);
            }
            let mut flags = 0x02;
            if !extra.is_empty() {
                flags |= 0x01;
            }
            if start > 0 {
                flags |= 0x08;
            }
            if end < packed[i].len() {
                flags |= 0x10;
            }
            let mut b = Vec::new();
            vint(2, &mut b);
            vint(flags, &mut b);
            if !extra.is_empty() {
                vint(extra.len() as u64, &mut b);
            }
            vint((end - start) as u64, &mut b);
            vint(0, &mut b); // file flags
            vint(e.data.len() as u64, &mut b);
            vint(0, &mut b); // attributes
            vint(0, &mut b); // stored
            vint(0, &mut b); // host
            vint(e.name.len() as u64, &mut b);
            b.extend_from_slice(e.name.as_bytes());
            b.extend_from_slice(&extra);
            put(b, &mut v, hc);
            v.extend_from_slice(&packed[i][start..end]);
        }
        let mut b = Vec::new();
        vint(5, &mut b);
        vint(0, &mut b);
        vint(u64::from(vi + 1 < total), &mut b);
        put(b, &mut v, hc);
        out.push(v);
    }
    out
}

fn iv_of(i: usize) -> [u8; 16] {
    let mut iv = [0x5a; 16];
    iv[0] = i as u8;
    iv
}

/// RAR 4 volumes, stored and unencrypted.
pub fn rar4(entries: &[Entry<'_>], per_volume: usize) -> Vec<Vec<u8>> {
    fn block(kind: u8, flags: u16, fields: &[u8], v: &mut Vec<u8>) {
        let size = (7 + fields.len()) as u16;
        let mut h = vec![kind];
        h.extend_from_slice(&flags.to_le_bytes());
        h.extend_from_slice(&size.to_le_bytes());
        h.extend_from_slice(fields);
        let crc = (crc32fast::hash(&h) & 0xffff) as u16;
        v.extend_from_slice(&crc.to_le_bytes());
        v.extend_from_slice(&h);
    }
    let mut volumes: Vec<Vec<(usize, usize, usize)>> = vec![Vec::new()];
    let mut room = per_volume;
    for (i, e) in entries.iter().enumerate() {
        let mut at = 0;
        loop {
            if room == 0 {
                volumes.push(Vec::new());
                room = per_volume;
            }
            let n = (e.data.len() - at).min(room);
            volumes.last_mut().unwrap().push((i, at, at + n));
            at += n;
            room -= n;
            if at == e.data.len() {
                break;
            }
        }
    }
    let total = volumes.len();
    volumes
        .iter()
        .enumerate()
        .map(|(vi, pieces)| {
            let mut v = crate::rar4::SIGNATURE.to_vec();
            block(0x73, if total > 1 { 0x0001 } else { 0 }, &[0; 6], &mut v);
            for &(i, start, end) in pieces {
                let e = &entries[i];
                let mut flags = 0x8000u16;
                if start > 0 {
                    flags |= 0x01;
                }
                if end < e.data.len() {
                    flags |= 0x02;
                }
                let mut f = Vec::new();
                f.extend_from_slice(&((end - start) as u32).to_le_bytes());
                f.extend_from_slice(&(e.data.len() as u32).to_le_bytes());
                f.push(2); // host: Windows
                f.extend_from_slice(&crc32fast::hash(e.data).to_le_bytes());
                f.extend_from_slice(&0u32.to_le_bytes());
                f.push(29);
                f.push(0x30); // stored
                f.extend_from_slice(&(e.name.len() as u16).to_le_bytes());
                f.extend_from_slice(&0x20u32.to_le_bytes());
                f.extend_from_slice(e.name.replace('/', "\\").as_bytes());
                block(0x74, flags, &f, &mut v);
                v.extend_from_slice(&e.data[start..end]);
            }
            block(0x7b, u16::from(vi + 1 < total), &[], &mut v);
            v
        })
        .collect()
}
