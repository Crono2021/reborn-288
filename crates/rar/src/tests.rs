use super::*;
use crate::writer::{Entry, rar4, rar5};
use async_trait::async_trait;
use futures::StreamExt;
use reborn_providers::{OpenedStream, Validators};

/// A volume in memory; counts the reads.
struct Mem {
    data: Vec<u8>,
    reads: std::sync::atomic::AtomicUsize,
}

#[async_trait]
impl ByteSource for Mem {
    async fn open(&self, offset: u64) -> Result<OpenedStream, SourceError> {
        self.open_range(offset, self.data.len() as u64).await
    }
    async fn open_range(&self, start: u64, end: u64) -> Result<OpenedStream, SourceError> {
        self.reads
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let data = self.data[start as usize..end as usize].to_vec();
        // odd chunk sizes, so blocks never line up with chunks
        let chunks: Vec<Result<Bytes, SourceError>> = data
            .chunks(1000)
            .map(|c| Ok(Bytes::copy_from_slice(c)))
            .collect();
        Ok(OpenedStream {
            stream: futures::stream::iter(chunks).boxed(),
            start_offset: start,
            validators: Validators::default(),
            range_supported: true,
            name_hints: Default::default(),
        })
    }
}

fn counted(raw: Vec<Vec<u8>>) -> (Vec<Volume>, Vec<Arc<Mem>>) {
    let mems: Vec<Arc<Mem>> = raw
        .into_iter()
        .map(|data| {
            Arc::new(Mem {
                data,
                reads: Default::default(),
            })
        })
        .collect();
    let vols = mems
        .iter()
        .map(|m| Volume::new(Arc::clone(m) as Arc<dyn ByteSource>, m.data.len() as u64))
        .collect();
    (vols, mems)
}

fn volumes(raw: Vec<Vec<u8>>) -> Vec<Volume> {
    counted(raw).0
}

fn pattern(n: usize, seed: u8) -> Vec<u8> {
    (0..n)
        .map(|i| (i as u32).wrapping_mul(2_654_435_761).to_le_bytes()[1] ^ seed)
        .collect()
}

async fn read(src: &MemberSource, start: u64, end: u64) -> Vec<u8> {
    let o = src.open_range(start, end).await.unwrap();
    assert_eq!(o.start_offset, start);
    let mut s = o.stream;
    let mut out = Vec::new();
    while let Some(c) = s.next().await {
        out.extend_from_slice(&c.unwrap());
    }
    out
}

async fn check_ranges(src: &MemberSource, data: &[u8]) {
    let n = data.len() as u64;
    assert_eq!(read(src, 0, n).await, data);
    for (a, b) in [
        (0, 1),
        (1, 17),
        (15, 33),
        (16, 32),
        (777, 5000),
        (n - 3, n),
        (n, n),
    ] {
        let (a, b) = (a.min(n), b.min(n));
        assert_eq!(
            read(src, a, b).await,
            &data[a as usize..b as usize],
            "{a}..{b}"
        );
    }
}

#[tokio::test]
async fn stored_rar5_members_are_read_across_volumes() {
    let movie = pattern(50_003, 1);
    let subs = pattern(1_234, 2);
    let raw = rar5(
        &[
            Entry {
                name: "Show S01/Show.S01E01.mkv",
                data: &movie,
            },
            Entry {
                name: "Show S01/Show.S01E01.srt",
                data: &subs,
            },
        ],
        7_000,
        None,
        0,
    );
    assert!(raw.len() > 7);
    let a = Archive::open(SetKind::Rar, volumes(raw), None, "")
        .await
        .unwrap();
    assert_eq!(a.members.len(), 2);
    let m = &a.members[0];
    assert_eq!(m.name, "Show S01/Show.S01E01.mkv");
    assert_eq!(m.file_name(), "Show.S01E01.mkv");
    assert_eq!(m.folders(), vec!["Show S01".to_string()]);
    assert!(m.stored && !m.encrypted);
    check_ranges(&a.source(0).unwrap(), &movie).await;
    check_ranges(&a.source(1).unwrap(), &subs).await;
}

#[tokio::test]
async fn encrypted_rar5_with_encrypted_headers() {
    let movie = pattern(40_000 + 5, 3);
    let raw = rar5(
        &[Entry {
            name: "La odisea (2026).mkv",
            data: &movie,
        }],
        9_999,
        Some("pjdo-test"),
        4,
    );
    let vols = volumes(raw);
    // the names cannot be read without the password
    assert!(matches!(
        Archive::open(SetKind::Rar, vols.clone(), None, "").await,
        Err(RarError::NeedsPassword)
    ));
    assert!(matches!(
        Archive::open(SetKind::Rar, vols.clone(), Some("wrong"), "").await,
        Err(RarError::WrongPassword)
    ));
    let a = Archive::open(SetKind::Rar, vols, Some("pjdo-test"), "")
        .await
        .unwrap();
    assert_eq!(a.members[0].name, "La odisea (2026).mkv");
    assert!(a.members[0].encrypted);
    assert_eq!(a.members[0].size, movie.len() as u64);
    check_ranges(&a.source(0).unwrap(), &movie).await;
}

#[tokio::test]
async fn a_missing_volume_is_reported() {
    let movie = pattern(30_000, 4);
    let mut raw = rar5(
        &[Entry {
            name: "m.mkv",
            data: &movie,
        }],
        8_000,
        None,
        0,
    );
    // last one missing
    let last = raw.pop().unwrap();
    assert!(matches!(
        Archive::open(SetKind::Rar, volumes(raw.clone()), None, "").await,
        Err(RarError::MissingVolume)
    ));
    // one in the middle missing
    raw.remove(1);
    raw.push(last);
    assert!(matches!(
        Archive::open(SetKind::Rar, volumes(raw), None, "").await,
        Err(RarError::MissingVolume)
    ));
}

#[tokio::test]
async fn rar4_stored_members() {
    let movie = pattern(25_000, 5);
    let raw = rar4(
        &[Entry {
            name: "Old/Movie.avi",
            data: &movie,
        }],
        6_000,
    );
    let a = Archive::open(SetKind::Rar, volumes(raw), None, "")
        .await
        .unwrap();
    assert_eq!(a.members[0].name, "Old/Movie.avi");
    check_ranges(&a.source(0).unwrap(), &movie).await;
}

#[tokio::test]
async fn plain_splits_are_joined() {
    let movie = pattern(10_000, 6);
    let raw: Vec<Vec<u8>> = movie.chunks(3_000).map(<[u8]>::to_vec).collect();
    let a = Archive::open(SetKind::Split, volumes(raw), None, "movie.mkv")
        .await
        .unwrap();
    assert_eq!(a.members[0].name, "movie.mkv");
    check_ranges(&a.source(0).unwrap(), &movie).await;
}

#[tokio::test]
async fn headers_cost_one_read_per_volume() {
    // volumes much larger than one read, like real ones
    let movie = pattern(650_000, 7);
    let raw = rar5(
        &[Entry {
            name: "m.mkv",
            data: &movie,
        }],
        200_000,
        Some("pw"),
        2,
    );
    assert_eq!(raw.len(), 4);
    let (vols, mems) = counted(raw);
    let a = Archive::open(SetKind::Rar, vols, Some("pw"), "")
        .await
        .unwrap();
    let reads: Vec<usize> = mems
        .iter()
        .map(|m| m.reads.load(std::sync::atomic::Ordering::Relaxed))
        .collect();
    // the start of each volume; the end only where the member ends
    assert_eq!(reads[..3], [1, 1, 1]);
    assert!(reads[3] <= 2, "{reads:?}");
    check_ranges(&a.source(0).unwrap(), &movie).await;
}

#[test]
fn derives_the_rar5_key_and_check() {
    // the same chain for 2^0..2^3 iterations stays self-consistent
    for log in 0..4 {
        let p = crypto::Params {
            kdf_log: log,
            salt: [7; 16],
            check: None,
        };
        let d = crypto::derive("secret", &p).unwrap();
        let p = crypto::Params {
            check: Some(crypto::check_value(&d)),
            ..p
        };
        assert!(d.matches(&p));
        assert!(!crypto::derive("other", &p).unwrap().matches(&p));
    }
}
