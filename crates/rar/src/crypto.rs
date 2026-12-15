//! RAR 5 encryption: keys from PBKDF2-HMAC-SHA256, the stored password
//! check and AES-256-CBC decryption that can start at any block.
//!
//! Written from RARLAB's public technote (`rarlab.com/technote.htm`): the
//! key is the PBKDF2 value after 2^log iterations; the password check value
//! is the same chain 32 iterations further, folded to 8 bytes.

use aes::Aes256;
use aes::cipher::{BlockCipherDecrypt, KeyInit};
use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};

use crate::RarError;

type HmacSha256 = Hmac<Sha256>;

/// Iteration counts above 2^24 are refused: an archive must not make us
/// spin for minutes.
const MAX_KDF_LOG: u8 = 24;
/// RAR uses at most this many bytes of a password.
const MAX_PASSWORD: usize = 127;

/// Encryption parameters of the headers of a volume or of one member.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Params {
    pub kdf_log: u8,
    pub salt: [u8; 16],
    /// Stored password check (8 bytes + 4 bytes of its SHA-256), if any.
    pub check: Option<[u8; 12]>,
}

/// Key and password check derived from a password and salt.
#[derive(Clone)]
pub(crate) struct Derived {
    pub key: [u8; 32],
    check: [u8; 8],
}

/// PBKDF2-HMAC-SHA256 (one 32-byte block) with taps after 2^log and
/// 2^log + 32 iterations.
pub(crate) fn derive(password: &str, p: &Params) -> Result<Derived, RarError> {
    if p.kdf_log > MAX_KDF_LOG {
        return Err(RarError::Corrupt("encryption iteration count".into()));
    }
    let pw = password.as_bytes();
    let pw = &pw[..pw.len().min(MAX_PASSWORD)];
    let mac = <HmacSha256 as hmac::KeyInit>::new_from_slice(pw).expect("any key length");
    let mut first = [0u8; 20];
    first[..16].copy_from_slice(&p.salt);
    first[16..].copy_from_slice(&1u32.to_be_bytes());
    let mut u: [u8; 32] = mac
        .clone()
        .chain_update(first)
        .finalize()
        .into_bytes()
        .into();
    let mut acc = u;
    let rounds = 1u32 << p.kdf_log;
    let mut key = if rounds == 1 { acc } else { [0u8; 32] };
    // iteration 1 is done; run to 2^log (key), then 32 more (check value)
    for i in 2..=rounds + 32 {
        u = mac.clone().chain_update(u).finalize().into_bytes().into();
        for (a, b) in acc.iter_mut().zip(u) {
            *a ^= b;
        }
        if i == rounds {
            key = acc;
        }
    }
    let mut check = [0u8; 8];
    for (i, b) in acc.iter().enumerate() {
        check[i % 8] ^= b;
    }
    Ok(Derived { key, check })
}

impl Derived {
    /// `false` only when the archive stores a (self-consistent) check value
    /// and the password does not match it.
    pub fn matches(&self, p: &Params) -> bool {
        let Some(stored) = p.check else {
            return true;
        };
        let sum = Sha256::digest(&stored[..8]);
        if sum[..4] != stored[8..] {
            // damaged check value: cannot tell
            return true;
        }
        stored[..8] == self.check
    }
}

/// AES-256-CBC decryption that keeps the chaining value between calls.
pub(crate) struct Cbc {
    cipher: Aes256,
    prev: [u8; 16],
}

impl Cbc {
    pub fn new(key: &[u8; 32], iv: [u8; 16]) -> Self {
        Self {
            cipher: Aes256::new(key.into()),
            prev: iv,
        }
    }

    /// Decrypts whole 16-byte blocks in place.
    pub fn decrypt(&mut self, data: &mut [u8]) {
        debug_assert_eq!(data.len() % 16, 0);
        for block in data.as_chunks_mut::<16>().0 {
            let c = *block;
            let mut b = aes::Block::from(c);
            self.cipher.decrypt_block(&mut b);
            for (i, x) in block.iter_mut().enumerate() {
                *x = b[i] ^ self.prev[i];
            }
            self.prev = c;
        }
    }
}

#[cfg(any(test, feature = "test-writer"))]
pub(crate) fn encrypt_cbc(key: &[u8; 32], iv: [u8; 16], data: &mut [u8]) {
    use aes::cipher::BlockCipherEncrypt;
    let cipher = Aes256::new(key.into());
    let mut prev = iv;
    for block in data.as_chunks_mut::<16>().0 {
        let mut x = [0u8; 16];
        for i in 0..16 {
            x[i] = block[i] ^ prev[i];
        }
        let mut b = aes::Block::from(x);
        cipher.encrypt_block(&mut b);
        block.copy_from_slice(&b);
        prev.copy_from_slice(&b);
    }
}

#[cfg(any(test, feature = "test-writer"))]
pub(crate) fn check_value(d: &Derived) -> [u8; 12] {
    let mut out = [0u8; 12];
    out[..8].copy_from_slice(&d.check);
    out[8..].copy_from_slice(&Sha256::digest(d.check)[..4]);
    out
}
