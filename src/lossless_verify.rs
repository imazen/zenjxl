// Copyright (c) Imazen LLC and the JPEG XL Project Authors.
// Licensed under AGPL-3.0-or-later. Commercial licenses at https://www.imazen.io/pricing

//! Self-verified lossless encode tuned for image-proxy deployment: fast on
//! typical content, multi-candidate verification exactly where a single
//! fixed config is measurably unreliable.
//!
//! Derived from a 6,841-rendition / 1,000-origin local sweep (2026-07-12,
//! stratified across all 21 imazen-26 content classes, 4–11 sizes per
//! origin, 32 configs — every curated `__expert` internal-params probe at
//! its non-default-aliasing efforts — with per-cell local encode timing;
//! zero byte drift vs the prior fleet sweep across 53,964 overlapping
//! cells). Policies were selected on the origin-parity train split, tuned
//! on validation, and the shipped policy was evaluated ONCE on the held-out
//! test split. Record: `benchmarks/proxy_policy_2026-07-12/` in this repo.
//!
//! The shipped policy (test-split numbers, vs the previous
//! palette-gated {e10_def±pal0, e6_def±pal0} policy):
//! - **34% faster** on average (4.06s vs 6.18s per image on the corpus mix,
//!   single-threaded 7950X) — the lean branch runs ONE encode at effort 9,
//!   which the sweep showed is both cheaper than effort 10 AND more often
//!   optimal (the e9/e10 byte ladder is non-monotonic).
//! - **1.9× lower mean byte overhead** vs the all-config oracle
//!   (0.79% vs 1.48%), p99 8.6% vs 40.1%, half as many >20% outliers.
//! - Both policies share one residual pathological family (fine-grid
//!   synthetic plots; worst single image ~80% vs ~76% — a wash).
//!
//! Lean cell (everything not gated): `mod-e9_lloyd-pal0` — effort 9,
//! `lloyd_max_buckets` on (won 63% of head-to-heads vs default in probe
//! sampling, net-positive, bounded downside), palette detection OFF
//! (palette hurts unpredictably on exactly the content where it engages;
//! disabling it is the better single default, and palette-ON cells are
//! reachable via the rich branch).
//!
//! Rich branch (low-color-count OR near-grayscale content, ~20–28% of a
//! mixed corpus — the regime with a measurably jagged effort × params RD
//! landscape): additionally `mod-e10_lloyd-pal0`, `mod-e9_seeds2`, and
//! `mod-e10_maxsamples8192` (a knob that LOSES on average but is the
//! oracle on this regime's worst family — +30–86% rescued), keep the
//! smallest. The gate is computed locally in one cheap pixel pass
//! (early-capped distinct-color count ≤ 256, mirroring zenanalyze's
//! `palette_fits_in_256`, OR a ≥99% near-gray pixel fraction — a
//! conservative in-codec analog of zenanalyze's `grayscale_score ≥ 0.99`,
//! which catches the same family at sizes where rescaling pushes the
//! distinct-color count past 256).
//!
//! The native encoder owns candidate selection. Verification here means
//! comparing encoded sizes. It does not perform a decode.

use alloc::vec::Vec;
use imgref::ImgRef;
use rgb::Rgb;
use whereat::ResultAtExt;

use crate::error::JxlError;

/// Encode RGB8 with the native lossless trial policy, retaining the facade error type.
pub fn encode_rgb8_lossless_verified(
    img: ImgRef<'_, Rgb<u8>>,
) -> Result<Vec<u8>, whereat::At<JxlError>> {
    jxl_encoder::convenience::encode_rgb8_lossless_trials(img).map_err_at(JxlError::Encode)
}
