//! Timing benches of the hot paths: block buffer decode, block buffer apply (bulk path, the host's write left out),
//! state mapping for older clients, and the chunk response encode. Ignored by default; run them in release:
//! `cargo test --release -- --ignored --nocapture bench_`. Each prints the best of a few runs.

use std::collections::{BTreeMap, HashMap};
use std::time::{Duration, Instant};

use crate::horizon_axiom_core::buf::{Reader, Writer};
use crate::horizon_axiom_core::buffer::{BlockBuffer, LongArrays};
use crate::horizon_axiom_core::request::codec::{chunk_response_packets, BlockStates};
use crate::horizon_axiom_core::setblock::buffer_packet::SetBlockBufferOperation;
use crate::horizon_axiom_core::setblock::queue::PendingOperation;
use crate::horizon_axiom_core::setblock::test_support::FakeHost;

/// The buffers' empty state, as in `FakeHost`.
const EMPTY: u32 = 0;
const GLOBAL_BITS: u8 = 15;

/// A build-like world: a bumpy ground of a few materials with "air" (a real state) over it, every fifth section
/// column a detailed build with 300 distinct states, and every seventh column left out (the empty state).
fn scene(x: i32, y: i32, z: i32) -> u32 {
    if (x + 3 * z).rem_euclid(7) == 0 {
        return EMPTY;
    }
    if ((x >> 4) + (z >> 4)).rem_euclid(5) == 0 {
        let v = (x.wrapping_mul(73_856_093) ^ y.wrapping_mul(19_349_663) ^ z.wrapping_mul(83_492_791)) as u32;
        return 100 + v % 300;
    }
    let surface = 40 + ((x * 31 + z * 17) & 7);
    if y > surface {
        2
    } else if y > surface - 3 {
        9
    } else if y > surface - 8 {
        10
    } else {
        20 + ((x ^ y ^ z) & 3) as u32
    }
}

/// `chunks` x `chunks` chunks, `sections` sections high from y 0.
fn scene_buffer(chunks: i32, sections: i32) -> BlockBuffer {
    let mut b = BlockBuffer::new(EMPTY, GLOBAL_BITS);
    for cx in 0..chunks {
        for cz in 0..chunks {
            for sy in 0..sections {
                for ly in 0..16 {
                    for lz in 0..16 {
                        for lx in 0..16 {
                            let s = scene(cx * 16 + lx as i32, sy * 16 + ly as i32, cz * 16 + lz as i32);
                            b.set_local(cx, sy, cz, lx, ly, lz, s);
                        }
                    }
                }
            }
        }
    }
    b
}

fn best_of(runs: usize, mut f: impl FnMut()) -> Duration {
    (0..runs)
        .map(|_| {
            let t = Instant::now();
            f();
            t.elapsed()
        })
        .min()
        .unwrap_or_default()
}

fn ns_per(d: Duration, n: usize) -> f64 {
    d.as_nanos() as f64 / n as f64
}

fn sizes() -> [(&'static str, i32, i32); 2] {
    // 256 sections = 1M blocks (8x8 chunks x 4), 4096 sections = 16M blocks (16x16 chunks x 16)
    [("1M", 8, 4), ("16M", 16, 16)]
}

#[test]
#[ignore]
fn bench_decode_block_buffer() {
    for (name, chunks, sections) in sizes() {
        let buffer = scene_buffer(chunks, sections);
        let mut w = Writer::new();
        buffer.save(&mut w).unwrap();
        let bytes = w.into_bytes();
        let blocks = buffer.section_count() * 4096;
        let d = best_of(3, || {
            let b = BlockBuffer::load(&mut Reader::new(&bytes), EMPTY, GLOBAL_BITS, LongArrays::Fixed).unwrap();
            assert_eq!(b.section_count(), buffer.section_count());
        });
        println!(
            "bench decode {name}: {} sections, {} KiB, {:.1} ms, {:.2} ns/block",
            buffer.section_count(),
            bytes.len() / 1024,
            d.as_secs_f64() * 1e3,
            ns_per(d, blocks)
        );
    }
}

/// The whole buffer in one tick (no budget): the core's own cost per block, the host's write left out.
#[test]
#[ignore]
fn bench_apply_block_buffer() {
    for (name, chunks, sections) in sizes() {
        let mut w = Writer::new();
        scene_buffer(chunks, sections).save(&mut w).unwrap();
        let bytes = w.into_bytes();
        let blocks = (chunks * chunks * sections) as usize * 4096;
        let mut best = Duration::MAX;
        for _ in 0..3 {
            let buffer = BlockBuffer::load(&mut Reader::new(&bytes), EMPTY, GLOBAL_BITS, LongArrays::Fixed).unwrap();
            let mut host = FakeHost::new("d");
            host.bulk = true;
            host.sink = true;
            host.blocks_per_tick = usize::MAX;
            let mut op = SetBlockBufferOperation::new(1, buffer, false);
            let t = Instant::now();
            while !op.is_finished() {
                op.tick(&mut host, "d").unwrap();
            }
            best = best.min(t.elapsed());
        }
        println!(
            "bench apply {name}: {} sections, {:.1} ms, {:.2} ns/block",
            blocks / 4096,
            best.as_secs_f64() * 1e3,
            ns_per(best, blocks)
        );
    }
}

/// An older client's buffer: every state through a mapping as costly as a cached id lookup (a SipHash map).
#[test]
#[ignore]
fn bench_map_states_for_an_older_client() {
    let (chunks, sections) = (8, 4);
    let table: HashMap<u32, u32> = (0..32768u32).map(|v| (v, v ^ 1)).collect();
    let blocks = (chunks * chunks * sections) as usize * 4096;
    let mut buffer = scene_buffer(chunks, sections);
    let d = best_of(3, || {
        buffer.map_states(GLOBAL_BITS, |v| table.get(&v).copied().unwrap_or(EMPTY));
    });
    println!("bench map_states 1M: {:.1} ms, {:.2} ns/block", d.as_secs_f64() * 1e3, ns_per(d, blocks));
}

/// A chunk data answer of 8x8 chunks x 24 sections (1536 sections, 6M blocks).
#[test]
#[ignore]
fn bench_encode_chunk_response() {
    let mut sections: BTreeMap<i64, Option<Box<BlockStates>>> = BTreeMap::new();
    for cx in 0..8 {
        for cz in 0..8 {
            for sy in -4..20 {
                let mut states: Box<BlockStates> = Box::new([0; 4096]);
                for (i, s) in states.iter_mut().enumerate() {
                    let (x, y, z) = (i as i32 & 15, (i as i32 >> 8) & 15, (i as i32 >> 4) & 15);
                    *s = scene(cx * 16 + x, sy * 16 + y, cz * 16 + z).max(1);
                }
                sections.insert(crate::horizon_axiom_core::request::pack_block_pos(cx, sy, cz), Some(states));
            }
        }
    }
    let blocks = sections.len() * 4096;
    let mut bytes = 0;
    let d = best_of(3, || {
        let packets = chunk_response_packets(7, &BTreeMap::new(), &sections, GLOBAL_BITS);
        bytes = packets.iter().map(Vec::len).sum::<usize>();
    });
    println!(
        "bench encode chunk response: {} sections, {} KiB, {:.1} ms, {:.2} ns/block",
        sections.len(),
        bytes / 1024,
        d.as_secs_f64() * 1e3,
        ns_per(d, blocks)
    );
}
