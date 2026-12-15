//! Throughput benchmark + output fingerprint for `StreamingPar2`.
//!
//! `par2_bench <file_bytes> <segment_bytes> <chunk_bytes> <redundancy%> [max_ram_bytes]`
//!
//! Feeds a deterministic pseudo-random stream (pre-generated, so only the
//! encoder is timed: wall clock from the first push to `finish`) and prints
//! MiB/s plus an
//! FNV-1a fingerprint of every generated volume, so two builds can be
//! compared for bit-identical output.

use bytes::Bytes;
use reborn_par2::{Par2Config, StreamingPar2};
use std::time::Instant;

fn fill(state: &mut u64, buf: &mut [u8]) {
    for chunk in buf.chunks_mut(8) {
        *state ^= *state << 13;
        *state ^= *state >> 7;
        *state ^= *state << 17;
        let b = state.to_le_bytes();
        chunk.copy_from_slice(&b[..chunk.len()]);
    }
}

/// Distinct pre-generated chunks, fed cyclically.
const POOL_CHUNKS: usize = 61;

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let num = |i: usize| a.get(i).and_then(|s| s.parse::<u64>().ok());
    let (Some(size), Some(seg), Some(chunk), Some(pct)) = (num(1), num(2), num(3), num(4)) else {
        eprintln!("usage: par2_bench <file_bytes> <segment_bytes> <chunk_bytes> <pct> [max_ram]");
        std::process::exit(2);
    };
    let cfg = Par2Config {
        redundancy_percent: pct as u8,
        max_ram_bytes: num(5),
    };
    let Some(mut enc) = StreamingPar2::new("bench.mkv".into(), 1, size, seg, cfg) else {
        println!("no PAR2 plan for this geometry");
        return;
    };
    let plan = enc.plan();
    // Pre-generate the input outside the timed region: the encoder works in
    // the background while the caller keeps feeding, so generation time
    // cannot simply be subtracted from the wall clock.
    let mut state = 0x9E37_79B9_7F4A_7C15u64;
    let pool: Vec<Bytes> = (0..POOL_CHUNKS)
        .map(|_| {
            let mut buf = vec![0u8; chunk.min(size) as usize];
            fill(&mut state, &mut buf);
            Bytes::from(buf)
        })
        .collect();
    let mut left = size;
    let mut i = 0usize;
    let t0 = Instant::now();
    while left > 0 {
        let n = left.min(chunk) as usize;
        enc.push_bytes(pool[i % POOL_CHUNKS].slice(..n));
        left -= n as u64;
        i += 1;
    }
    let vols = enc.finish().expect("finish");
    let secs = t0.elapsed().as_secs_f64();
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    let mut total = 0u64;
    for v in &vols {
        for b in v.file_name.bytes().chain(v.to_vec()) {
            h = (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3);
        }
        total += v.len();
    }
    println!(
        "slice={} in={} rec={} | {:.1} MiB/s ({:.2}s) | vols={} bytes={} fnv={:016x}",
        plan.slice_size,
        plan.input_slices,
        plan.recovery_slices,
        size as f64 / 1048576.0 / secs,
        secs,
        vols.len(),
        total,
        h
    );
}
