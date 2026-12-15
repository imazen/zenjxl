// Copyright (c) Imazen LLC.
// Licensed under AGPL-3.0-or-later. Commercial licenses at https://www.imazen.io/pricing
//
//! Parallel-build determinism for the JPEG XL paths with worker-invariant
//! output. The sweep harness uses one worker. These tests exercise the same
//! VarDCT modes and explicit Modular tree policies with dedicated and ambient
//! pools.
//!
//! Modular `SectionedTrees::Auto` can select local trees when a low-effort
//! job runs with multiple workers. The shared fingerprint records that
//! policy separately from serial execution. These tests cover automatic
//! trees at effort 9, where that thread-dependent decision is inactive.
//!
//! Sizing: 512×384 RGB8 (196,608 px) with a noise band so the modular
//! tree learner sees far more than the e≤7 `parallel_root_threshold`
//! (8192 samples; 4096 at e≥8) and actually takes the root-split fork
//! (confirmed with `JXL_DBG_PARALLEL_TREE=1`: `gate=true` + root splits
//! on every lossless cell), and so the VarDCT path has more than one
//! 256×256 group to fan out.

#![cfg(all(feature = "parallel", feature = "encode"))]

use jxl_encoder::api::SectionedTrees;
use zenjxl::{LosslessConfig, LossyConfig, PixelLayout};

const W: u32 = 512;
const H: u32 = 384;

/// Mixed-content RGB8: smooth gradient (top third), LCG noise band
/// (middle third — keeps the post-dedup sample count high), bars +
/// speckle (bottom third — small-DCT / IDENTITY friendly).
fn synthetic_rgb8() -> Vec<u8> {
    let mut out = Vec::with_capacity((W * H * 3) as usize);
    let mut state: u32 = 0x2468_ACE1;
    for y in 0..H {
        for x in 0..W {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let noise = (state >> 24) as u8;
            let (r, g, b) = if y < H / 3 {
                let v = ((x + y) * 255 / (W + H / 3 - 2)) as u8;
                (v, v.wrapping_add(20), v.wrapping_sub(20))
            } else if y < 2 * H / 3 {
                (noise, noise.rotate_left(3), noise ^ 0xA5)
            } else {
                let bars_g: u8 = if (x / 4) % 2 == 0 { 30 } else { 220 };
                let speckle = noise & 0x3F;
                (
                    (x as u8) ^ 0x55,
                    bars_g,
                    ((x as u8) ^ 0x55).wrapping_add(speckle) | 0x10,
                )
            };
            out.extend_from_slice(&[r, g, b]);
        }
    }
    out
}

fn encode_lossless(effort: u8, mode: SectionedTrees, threads: usize, px: &[u8]) -> Vec<u8> {
    LosslessConfig::new()
        .with_effort(effort)
        .with_sectioned_trees(mode)
        .with_threads(threads)
        .encode(px, W, H, PixelLayout::Rgb8)
        .unwrap_or_else(|e| panic!("lossless e{effort} {mode:?} threads={threads}: {e:?}"))
}

fn encode_lossy(effort: u8, threads: usize, px: &[u8]) -> Vec<u8> {
    LossyConfig::new(1.0)
        .with_effort(effort)
        .with_threads(threads)
        .encode(px, W, H, PixelLayout::Rgb8)
        .unwrap_or_else(|e| panic!("lossy e{effort} threads={threads}: {e:?}"))
}

/// `0` = ambient rayon pool, `1` = forced sequential, `N >= 2` = a
/// dedicated N-thread pool (per `with_threads` upstream docs). Every one
/// of them must match the sequential bytes exactly.
const THREAD_COUNTS: [usize; 3] = [2, 4, 0];

fn assert_thread_invariant(label: &str, encode: impl Fn(usize) -> Vec<u8>) {
    let sequential = encode(1);
    assert_eq!(
        &sequential[..2],
        &[0xFF, 0x0A],
        "{label}: not a JXL codestream"
    );
    for &n in &THREAD_COUNTS {
        let parallel = encode(n);
        assert!(
            parallel == sequential,
            "{label}: threads={n} output ({} B) differs from threads=1 ({} B) — \
             expected this configuration to be worker-invariant",
            parallel.len(),
            sequential.len()
        );
    }
}

/// Every explicit sectioned-trees mode must be thread-invariant at the
/// efforts where `Auto` is thread-dependent (e≤7) and above (e9). This
/// is the proof that the divergence documented in the module docs is
/// the `Auto` policy alone, not the parallel encode machinery.
#[test]
fn lossless_explicit_sectioned_modes_threads_byte_identical() {
    let px = synthetic_rgb8();
    for mode in [
        SectionedTrees::Off,
        SectionedTrees::On,
        SectionedTrees::Hybrid,
    ] {
        for effort in [5u8, 7, 9] {
            assert_thread_invariant(&format!("lossless e{effort} {mode:?}"), |t| {
                encode_lossless(effort, mode, t, &px)
            });
        }
    }
}

/// The default (`Auto`) lossless config is thread-invariant at e9,
/// where upstream's thread arm (`effort <= 7`) cannot fire.
#[test]
fn lossless_e9_default_threads_byte_identical() {
    let px = synthetic_rgb8();
    assert_thread_invariant("lossless e9 Auto", |t| {
        encode_lossless(9, SectionedTrees::Auto, t, &px)
    });
}

#[test]
fn lossy_e7_threads_byte_identical() {
    let px = synthetic_rgb8();
    assert_thread_invariant("lossy e7 d1.0", |t| encode_lossy(7, t, &px));
}

#[test]
fn lossy_e9_threads_byte_identical() {
    let px = synthetic_rgb8();
    assert_thread_invariant("lossy e9 d1.0", |t| encode_lossy(9, t, &px));
}

/// At e7 the automatic tree policy can change the compressed bytes.
#[cfg(feature = "decode")]
#[test]
fn lossless_e7_auto_preserves_pixels_across_worker_counts() {
    use zenpixels::PixelFormat;

    let px = synthetic_rgb8();
    for threads in [0, 1, 4] {
        let encoded = encode_lossless(7, SectionedTrees::Auto, threads, &px);
        for parallel in [None, Some(false)] {
            let decoded =
                zenjxl::decode_with_parallel(&encoded, None, &[PixelFormat::RGB8_SRGB], parallel)
                    .unwrap();
            let pixels = decoded.pixels.as_view();
            assert_eq!((pixels.width(), pixels.height()), (W, H));
            for y in 0..H {
                let start = (y * W * 3) as usize;
                assert_eq!(pixels.row(y), &px[start..start + (W * 3) as usize]);
            }
        }
    }
}
