//! Budgeted sweep-plan construction over the JXL encoder knob space.
//!
//! Port of zenjpeg's variant-generation patterns (see
//! `zenjpeg/docs/VARIANT_GENERATION.md`) to the JXL wrapper. Turns the
//! combinatorial knob space — mode × effort × strategy × expert
//! internal-params × quality — into a **finite, auditable list of encode
//! cells**:
//!
//! 1. **Mode discrimination** — lossy (VarDCT) and lossless (modular)
//!    knobs live on separate variant types ([`LossyVariant`](crate::sweep::LossyVariant) /
//!    [`LosslessVariant`](crate::sweep::LosslessVariant)). A lossless cell cannot spell a butteraugli
//!    distance or a noise flag; a lossy cell cannot spell an MA-tree
//!    knob. Combinations rejected by jxl-encoder's `validate()` are
//!    skipped and *reported*, never silently lost.
//! 2. **Quality grid** — [`QualityGrid`](crate::sweep::QualityGrid) encodes the sweep discipline
//!    (step-5 floor for benchmarks, denser grids for training; low-q
//!    coverage never thinned preferentially). The grid applies to lossy
//!    cells only: lossless strata have no quality axis, which is the
//!    grid-level form of mode discrimination.
//! 3. **Fingerprint dedup** — every cell gets a byte-identity
//!    fingerprint over its *resolved* state. The marquee alias for JXL:
//!    the generic-quality calibration table plateaus at `q <= 20` (all
//!    map to native quality 5.0 → distance 8.5), so the five lowest
//!    step-5 grid points collapse into one encode with merged ids
//!    recorded as aliases. Quality-vs-distance spellings of the same
//!    resolved distance merge the same way.
//! 4. **Budget ladder** — [`SweepBuilder::with_budget`](crate::sweep::SweepBuilder::with_budget) reduces
//!    deterministically: collapse low-tier mode axes one value at a
//!    time (recorded in [`SweepPlan::dropped`](crate::sweep::SweepPlan::dropped)), then coarsen the
//!    quality grid uniformly (endpoints kept, never below 11 points),
//!    and finally set [`SweepPlan::over_budget`](crate::sweep::SweepPlan::over_budget) rather than sample
//!    silently. No silent caps.
//! 5. **Queue ordering** — cells are emitted main-effects-first: the
//!    all-defaults stratum of each mode, then every single-deviation
//!    stratum, then interaction combos, milder deviations first.
//!    Quality runs ascending *within* each lossy stratum so an RD curve
//!    is never half-measured; a truncated queue is safe at any stratum
//!    boundary. [`SweepCell::deviations`](crate::sweep::SweepCell::deviations) exposes the priority class.
//!
//! # Scalar bounds and step provenance
//!
//! Curated steps come from values that already ship inside jxl-encoder
//! (effort-ladder defaults, named preset constructors, documented
//! ranges) — not from invented grids. Empirical validation lives in
//! `examples/sweep_validate.rs`; re-run it whenever these axes or the
//! fingerprint change.
//!
//! | knob | bound | curated steps (modes_full) | provenance |
//! |---|---|---|---|
//! | effort (lossy) | 1–10 | 7, 5, 9, 3, 10 | 7 = `LossyConfig::new` default; ladder semantics in jxl-encoder `effort.rs` per-effort schedules |
//! | effort (lossless) | 1–10 | 7, 5, 9, 3, 1 | same; e1 = fixed-tree fast path |
//! | strategy | enum | Zenjxl, Libjxl, LeanFaster | W44-128 bundles; Zenjxl = shipping default, Libjxl = strict-parity |
//! | encoder mode | enum | Reference, Experimental | jxl-encoder `EncoderMode` |
//! | epf_level | −1–3 | −1, 0, 3 | libjxl `--epf` range; −1 = auto (default) |
//! | gaborish | bool | default, off | effort-profile default; user-disableable mode |
//! | ans | bool | default, off | `with_ans`; off = prefix coding |
//! | progressive | enum | Single, QuantizedAcFullAc, Quantized3Pass | `ProgressiveMode` variants |
//! | faster_decoding | 0–4 | lossy: 0, 4; lossless: 0, 2 | Native tiers. VarDCT tiers simplify entropy and can suppress large transforms and filters. Modular tier 2 selects small groups when the size is automatic. |
//! | noise | bool | off, on | `with_noise` synthesis |
//! | alpha (lossy, CLASS-CONDITIONAL) | [`AlphaCoding`](crate::sweep::AlphaCoding) | `modes_full_alpha` only: Lossless, Quantized(2), Quantized(10), Squeezed(2), Squeezed(10) | `with_alpha_distance` + `with_alpha_squeeze`. The alpha quantizer is `q = floor(0.025·d·bitdepth_correction·0.35·1.1·163.84)` (jxl-encoder `compute_extra_pixel_quantizer`, libjxl `enc_modular.cc:973-1027`), so at 8-bit alpha `d = 2 → q = 3`, `d = 10 → q = 15`, and **`d ≤ 1.0 → q = 1 ≡ Lossless`** (the neutral-value no-op spelling — measured byte-identical 2026-08-28; never curate it). Squeezed = the responsive=1 Haar path (upstream chunk 2/2.b/3 — engaged only with `d > 0` AND a non-constant alpha plane). Byte-inert without an alpha plane — see the class-conditional note below |
//! | keep_invisible (lossy, CLASS-CONDITIONAL) | bool | `modes_full_alpha` only: false, true | `with_keep_invisible(true)` = skip the `SimplifyInvisible` pre-pass (libjxl `cparams.keep_invisible`). Live only with alpha = 0 pixels present; measured 2026-08-28: +50..+100 % bytes on a sprite with noisy RGB under its transparent background |
//! | zero_invisible (lossless, CLASS-CONDITIONAL) | bool | `modes_full_alpha` only: false, true | `LosslessConfig::with_keep_invisible(false)` = zero RGB under alpha = 0 before the modular coder (decoded VISIBLE pixels stay exact — the harness's lossless gate compares alpha exactly and RGB only where alpha > 0 for this step). Measured 2026-08-28: −92..−94 % bytes on the noisy-under-transparent sprite, e5/e7/e9 |
//! | k_info_loss_mul_base | > 0 | 1.3 probe | libjxl PR #4506 experimental value (reference = 1.2) |
//! | k_ac_quant (SCALAR) | > 0, finite | 0.575, 0.65, 0.88, 1.0 | default 0.765 = libjxl `kAcQuant` (`enc_adaptive_quantization.cc`); 0.65 = the measured jxl-encoder#25 flip value (RULED OUT as a default, sanctioned as the learned-dispatch axis — follow-on C); the rest extend log-≈symmetrically (×0.75, ×1.15, ×1.31) so the aggressive (coarser-field) end is as dense as the refine end |
//! | fine_grained_step (SCALAR) | 1–8 (`validation.rs` `FINE_GRAINED_STEP_RANGE`) | 1, 3 | per-effort default 2 (e1–9), 1 at e10 (`effort.rs`); jxl-encoder#43 chunk 2d sweep axis. **4 and 8 are structurally dead**: the only consumer is the non-aligned 32×32-class pass (`ac_strategy.rs` `step_by(step)` + `(cy\|cx) % 4 == 0` skip), so any multiple-of-4 step skips every position ≡ `non_aligned_eval=false`. 3 is the smallest live coarser-than-default value |
//! | entropy_mul_table | preset (SCALAR ×12) | experimental(), screenshot_suppressed(), high_d_photo_smooth_suppressed() probes | named `EntropyMulTable` constructors: PR #4506 experimental; the GPU-bisected screen-content lift table (default-off pending the wider sweep this axis feeds); the W44-29 smooth-photo 16/32-class lowering table. reference() is the Reference-mode default |
//! | lossy_search_seeds | ≥ 1 | (none — see note) | RFC#45: e9+ default. Acts only inside jxl-encoder's `butteraugli-loop`. zenjxl's *own* `__expert` build does not enable that feature — but **downstream consumers can and do** (zenmetrics-cli's sweep binary enables `butteraugli-loop`+`ssim2-loop`+`zensim-loop`+`rate-control` via a direct jxl-encoder dep), so in the actual sweep binary the loop runs (it's the per-encode butteraugli quant-refinement — the heaptrack-confirmed 739 MB allocator) and this knob is **live, not inert**. Left at default today = a real ablation gap, NOT a justified skip; revisit in a dedicated loop-knob probe round (with `butteraugli_iters` / `tree_learn_seeds` / `patch_ref_tree_learning`). Corrected 2026-06-25 (user-surfaced). |
//! | nb_rcts_to_try | 0–19 | 1 probe | `Some(1)` per jxl-encoder#67 (identity-RCT-only — `Some(0)` falls back to GBR_SUBGR and can coincide with the search winner). A 19-wide probe was dropped 2026-06-10: zero new winners over the 7-candidate e7 default across the validation corpus |
//! | wp_num_param_sets | 0–5 | 5 probe | effort schedule (0 at e<8, 2 at e8, 5 at e9+) |
//! | tree_max_buckets | ≥ 1 | 256 probe | effort schedule (32/48/64/96/128/256) |
//! | tree_num_properties | 1–16 | 16 probe | effort schedule (3/4/5/7/10/16) |
//! | tree_sample_fraction | 0–1 | 0.25 probe (`frac025`, with `tree_max_samples_fixed = Some(0)`); `Some(0.0)` also rides `maxsamples8192` | effort schedule (0.15 at e≤4, 0.25 at e5, 0.35 at e6, 0.5 at e7, 0.55 at e8, 0.65 at e9+; `effort.rs`). Consumed via `LosslessConfig::effective_profile`, but **stride-quantized** (`ceil(1/f)`): values in (0.5, 1.0) alias the e7 default, so a probe must sit at a distinct stride — 0.25 → 4 vs 2. Liveness run 2026-08-28 (`benchmarks/sweep_validate_jxl_2026-08-28.tsv`): bytes differ on 7/8 corpus images at e7, +2.57 % mean, +11.08 % max (fewer tree samples → weaker tree), byte-identical only on `tiny64`, because `max_tree_samples_from_profile` (upstream `modular/tree_learn.rs:2955`) is `((pixels * f) as usize).max(65_536)` — at 4,096 px both 0.5 and 0.25 clamp to the same 65,536-sample floor, so no image under ~131 kpx (~262 kpx at 0.25) can register this axis at all |
//! | tree_learn_seeds | ≥ 1 | 2 probe | RFC#45 chunk 5 (1 at e≤9, 2 at e10) |
//! | lloyd_max_buckets | bool | on probe | EX-J5 Lloyd-Max bucket boundaries |
//! | gather_dedup | bool | (none) | issue #41 Phase 2. Validated byte-identical to the sort-only path on the whole 2026-06-10 corpus (the post-sort dedup converges); stays in the fingerprint, not worth an axis slot |
//! | modular predictor | 0–15 | 6 (Weighted), 0 (Zero) | upstream predictor ids; None = per-effort selection. 5 (Gradient) and 15 byte-alias the e7 default (validated 2026-06-10) — the #67 trap |
//! | group_size_shift | 0–3 | 0 (128), 3 (1024) | `128 << shift`; None = 256 default |
//! | quality | 0–100 | grids in [`QualityGrid`](crate::sweep::QualityGrid) | step-5 floor / training-dense per the sweep discipline |
//!
//! **Deliberately excluded axes** (no silent caps — exclusions are
//! documented): `resampling` (changes output geometry class; belongs in
//! a dedicated downscale study), `chroma_subsampling` (non-444 modes
//! are rejected by the encoder today — jxl-encoder's
//! `vardct/chroma_subsampling.rs` ships the conversion helpers, the
//! pipeline wiring is still queued upstream; #47 itself is a closed PR),
//! `photon_noise_iso` / `manual_noise_lut`
//! (parameterized noise needs its own grid), lossless `lz77` /
//! `lz77_method` / `patches` (setters accepted but not consumed by the
//! lossless multi-group path — jxl-encoder#69 item 1; `lz77` measured
//! inert on the 2026-06-10 corpus; they return as axes when plumbed —
//! NOTE `palette_colors` is NOT on this list any more: it became a real
//! [`LosslessAxes::palette_colors`](crate::sweep::LosslessAxes::palette_colors) axis on 2026-07-02), `splines` / `force_strategy`
//! / `max_strategy_size` (debug knobs), `lossy_palette` (changes pixels
//! under a "lossless" config; needs metric-class treatment),
//! `butteraugli_iters` and the perceptual-loop family (feature-gated,
//! interacts with `butteraugli-loop` builds), container/metadata knobs
//! (orthogonal to encode params; pinned by the harness), threading
//! knobs (pinned to one worker in the harness). The fingerprint records
//! the native Modular tree policy, including whether its automatic mode
//! can select local trees when the job runs in parallel.
//!
//! **Class-conditional axes** (playbook pattern 10, third lie): the
//! alpha knobs — lossy [`LossyVariant::alpha`](crate::sweep::LossyVariant::alpha)
//! / [`LossyVariant::keep_invisible`](crate::sweep::LossyVariant::keep_invisible),
//! lossless
//! [`LosslessVariant::zero_invisible`](crate::sweep::LosslessVariant::zero_invisible) — are
//! byte-inert on content without an alpha plane, so they are NOT in
//! `modes_full` (an RGB corpus would trip the inert-step gate
//! *correctly*). They live in the per-class preset
//! [`SweepAxes::modes_full_alpha`](crate::sweep::SweepAxes::modes_full_alpha), and the harness runs them on an
//! RGBA leg with the two-sided check: every step must change bytes ON
//! the alpha class AND leave Rgb8-layout output byte-identical
//! (`tests/alpha_axes_class_conditional.rs` is the CI-sized gate;
//! `examples/sweep_validate.rs` the corpus one). Every variant carries
//! the fields (the fingerprint hashes them); only the curated axis
//! membership is class-scoped.
//!
//! The plan is **per config-cell**; multiply by corpus images and size
//! buckets with [`SweepPlan::encodes`](crate::sweep::SweepPlan::encodes) to get the real encode count.
//! Persistence of encoded bytes/diffmaps and metric scoring belong to
//! the harness consuming this plan, not here.

use alloc::borrow::ToOwned;
use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use core::hash::{Hash, Hasher};

use crate::resolved_state::{Fingerprint, ResolvedState, float_bits};
use jxl_encoder::ANSHistogramStrategy;
use jxl_encoder::api::EncoderStrategy;
use jxl_encoder::{
    EncoderMode, EntropyMulTable, LosslessConfig, LosslessInternalParams, LossyConfig,
    LossyInternalParams, ProgressiveMode, RctType, calibrated_jxl_quality, quality_to_distance,
};

// ============================================================================
// Resolution helpers (the same code the encoder runs)
// ============================================================================

/// Resolve a generic quality (0–100, libjpeg-turbo scale) to the
/// butteraugli distance the encoder will actually run with.
///
/// This is **the same two-function chain** `JxlEncoderConfig` uses when
/// `with_generic_quality` rebuilds its lossy config
/// (`quality_to_distance(calibrated_jxl_quality(q))`), so plans and
/// fingerprints cannot drift from encode reality. The calibration table
/// plateaus at `q <= 20` (native quality 5.0 → distance 8.5): grid
/// points in that range resolve to the *same* distance and fingerprint-
/// dedupe into one cell.
#[must_use]
pub fn resolve_distance_for_quality(generic_q: f32) -> f32 {
    quality_to_distance(calibrated_jxl_quality(generic_q))
}

// ============================================================================
// Variants: knobs live on the mode that uses them
// ============================================================================

/// A labelled [`LossyInternalParams`] bundle for use as a sweep-axis
/// value. The label is the id token; keep it short, unique within the
/// axis, and stable across runs.
#[derive(Clone, Debug)]
pub struct NamedLossyParams {
    /// Short id token (e.g. `"def"`, `"dct64off"`).
    pub label: String,
    /// The overrides; all-`None` keeps every effort-derived default.
    pub params: LossyInternalParams,
}

impl NamedLossyParams {
    /// The all-defaults bundle (label `"def"`).
    #[must_use]
    pub fn default_probe() -> Self {
        Self {
            label: "def".to_owned(),
            params: LossyInternalParams::default(),
        }
    }

    /// A labelled override bundle.
    #[must_use]
    pub fn new(label: &str, params: LossyInternalParams) -> Self {
        Self {
            label: label.to_owned(),
            params,
        }
    }
}

/// A labelled [`LosslessInternalParams`] bundle for use as a sweep-axis
/// value.
#[derive(Clone, Debug)]
pub struct NamedLosslessParams {
    /// Short id token (e.g. `"def"`, `"rct1"`).
    pub label: String,
    /// The overrides; all-`None` keeps every effort-derived default.
    pub params: LosslessInternalParams,
}

impl NamedLosslessParams {
    /// The all-defaults bundle (label `"def"`).
    #[must_use]
    pub fn default_probe() -> Self {
        Self {
            label: "def".to_owned(),
            params: LosslessInternalParams::default(),
        }
    }

    /// A labelled override bundle.
    #[must_use]
    pub fn new(label: &str, params: LosslessInternalParams) -> Self {
        Self {
            label: label.to_owned(),
            params,
        }
    }
}

/// How a lossy cell codes its alpha extra channel (class-conditional:
/// every arm is byte-inert on input without an alpha plane, so these
/// are axes of [`SweepAxes::modes_full_alpha`] only).
///
/// One enum rather than `alpha_distance: Option<f32>` + `alpha_squeeze:
/// bool` so the planner cannot spell squeeze-without-a-distance (which
/// upstream treats as not engaged — a guaranteed inert step). The
/// distance is the libjxl `--alpha_distance` value; the effective
/// integer quantizer at 8-bit alpha is `floor(1.577·d)` (module-docs
/// table), so `Quantized(d ≤ 1.0)` is byte-identical to `Lossless` —
/// a neutral-value no-op spelling that must never be curated
/// (`alpha_axes_carry_no_neutral_spelling` pins the presets).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum AlphaCoding {
    /// Upstream default: lossless alpha (gradient predictor + LZ77 RLE;
    /// `alpha_distance = None`, no squeeze).
    Lossless,
    /// `with_alpha_distance(Some(d))` on the no-squeeze (responsive=0)
    /// integer pixel quantizer.
    Quantized(f32),
    /// `with_alpha_distance(Some(d)).with_alpha_squeeze(true)`: the
    /// responsive=1 Haar-squeeze path with per-band quantizers. Upstream
    /// skips the squeeze (falls back to [`Self::Quantized`] behaviour)
    /// when the alpha plane is a single constant.
    Squeezed(f32),
}

impl AlphaCoding {
    /// `(alpha_distance, alpha_squeeze)` as the two upstream setters see
    /// them.
    #[must_use]
    pub fn setters(self) -> (Option<f32>, bool) {
        match self {
            Self::Lossless => (None, false),
            Self::Quantized(d) => (Some(d), false),
            Self::Squeezed(d) => (Some(d), true),
        }
    }
}

/// One lossy (VarDCT) encode variant with its resolved distance.
///
/// Only knobs that are live on the lossy path exist here; modular tree
/// knobs are structurally unspellable (they live on
/// [`LosslessVariant`]).
#[derive(Clone, Debug)]
pub struct LossyVariant {
    /// Resolved butteraugli distance (> 0). When the cell came from a
    /// generic-quality grid this was produced by
    /// [`resolve_distance_for_quality`].
    pub distance: f32,
    /// Effort 1–10 (7 = upstream default).
    pub effort: u8,
    /// W44-128 improvements bundle.
    pub strategy: EncoderStrategy,
    /// Reference (libjxl algorithm parity) vs Experimental.
    pub encoder_mode: EncoderMode,
    /// Expert internal-params overrides (label + bundle).
    pub internal: NamedLossyParams,
    /// `None` = effort-profile default; `Some` pins the gaborish filter.
    pub gaborish: Option<bool>,
    /// Edge-preserving filter level: −1 auto (default), 0 off, 1–3 fixed.
    pub epf_level: i8,
    /// Progressive rendering mode.
    pub progressive: ProgressiveMode,
    /// Film-grain noise synthesis.
    pub noise: bool,
    /// libjxl `--faster_decoding` tier 0–4.
    pub faster_decoding: u8,
    /// `None` = effort-profile default; `Some(false)` = prefix coding.
    pub ans: Option<bool>,
    /// Alpha extra-channel coding (class-conditional — see
    /// [`AlphaCoding`]). `Lossless` is the upstream default.
    pub alpha: AlphaCoding,
    /// `true` = `with_keep_invisible(true)`: skip the `SimplifyInvisible`
    /// pre-pass that smears RGB under alpha = 0 pixels before XYB.
    /// `false` (upstream default) runs it. Class-conditional: byte-inert
    /// unless the input has an alpha plane with alpha = 0 pixels.
    pub keep_invisible: bool,
}

impl LossyVariant {
    /// Build the actual encoder config. `with_effort` is applied first
    /// because it re-derives profile defaults (gaborish, ans, epf, …);
    /// pinned knobs are applied after so they survive.
    #[must_use]
    pub fn build(&self) -> LossyConfig {
        let (alpha_distance, alpha_squeeze) = self.alpha.setters();
        let mut c = LossyConfig::new(self.distance)
            .with_effort(self.effort)
            .with_mode(self.encoder_mode)
            .with_strategy(self.strategy.clone())
            .with_epf_level(self.epf_level)
            .with_progressive(self.progressive)
            .with_noise(self.noise)
            .with_faster_decoding(self.faster_decoding)
            .with_internal_params(self.internal.params.clone())
            .with_alpha_distance(alpha_distance)
            .with_alpha_squeeze(alpha_squeeze)
            .with_keep_invisible(self.keep_invisible);
        if let Some(g) = self.gaborish {
            c = c.with_gaborish(g);
        }
        if let Some(a) = self.ans {
            c = c.with_ans(a);
        }
        c
    }
}

/// One lossless (modular) encode variant.
///
/// No distance, no noise, no VarDCT knobs — those are structurally
/// unspellable here. Also deliberately absent: `lz77`, `lz77_method`,
/// and `patches` — those `LosslessConfig` setters are accepted but not
/// consumed by the lossless multi-group path today (jxl-encoder#69
/// item 1, proven inert by `sweep_validate` 2026-06-10). Knobs live on
/// the variant only when they act; these return as axes when upstream
/// plumbs them. `palette_colors` WAS on this list until 2026-07-02 —
/// jxl-encoder#69 item 2 shipped palette detection, and the knob is now
/// a real field below (see [`Self::palette_colors`]).
#[derive(Clone, Debug)]
pub struct LosslessVariant {
    /// Effort 1–10 (7 = upstream default).
    pub effort: u8,
    /// Reference vs Experimental. NOTE: `EffortProfile::lossless` is
    /// currently mode-invariant (validated inert at e7 across the
    /// harness corpus), so curated axes sweep `Reference` only; the
    /// field stays because the upstream profile constructor consumes
    /// it and Experimental divergences may ship later.
    pub encoder_mode: EncoderMode,
    /// Expert internal-params overrides (label + bundle).
    pub internal: NamedLosslessParams,
    /// `None` = per-effort predictor selection; `Some(0..=15)` forces
    /// one. Plumbing validated 2026-06-10: `Some(0)` (Zero) inflates a
    /// CID22-512 photo 3×; beware default-aliases — `Some(5)`
    /// (Gradient) IS the e7 default selection and byte-aliases `None`
    /// (the jxl-encoder#67 "override equals fallback" trap).
    pub predictor: Option<u8>,
    /// Modular group dimension `128 << shift`; `None` = 256 default.
    pub group_size_shift: Option<u8>,
    /// libjxl `--faster_decoding` tier 0–4. Tier 2 forces small groups
    /// on the modular path when no explicit group size is set.
    pub faster_decoding: u8,
    /// Palette-transform colour cap (`with_modular_palette_colors`).
    /// `None` = built-in 1024 default (palette detection runs whenever
    /// the content qualifies); `Some(0)` disables palette detection
    /// entirely. **Genuinely content-dependent, not a fixed win**:
    /// measured 2026-07-02 on a fine-grid + sparse-color-dot synthetic
    /// (32 colours) — default (palette on) 16,723 B vs `Some(0)` 3,011
    /// B, a **5.5× regression from the palette transform** on this
    /// pattern, while jxl-encoder#69 item 2's own bench showed −30% to
    /// −44% wins on blocky/polygon low-colour content. The palette
    /// transform remaps pixels through an index channel, which helps
    /// when nearby index values stay spatially/predictively coherent
    /// (flat regions, polygons) and hurts when the source structure
    /// (e.g. a fine periodic grid) has strong spatial predictability
    /// in RGB space that the index remapping destroys. This axis was
    /// absent from every sweep before 2026-07-02 (see the module docs'
    /// former "deliberately excluded axes" list, which cited
    /// jxl-encoder#69 — closed 2026-06-11, items 2/3 shipped
    /// `dd6b393f`/screenshot-verified; only item 1, lz77, remained
    /// genuinely inert at the sweep level).
    pub palette_colors: Option<i64>,
    /// `true` = `LosslessConfig::with_keep_invisible(false)`: zero the
    /// RGB samples under alpha = 0 pixels before the modular coder.
    /// Decoded VISIBLE pixels stay bit-exact; the invisible RGB is not
    /// preserved (so a whole-buffer exactness check must mask to the
    /// visible, alpha-nonzero pixels for this step). `false` (upstream
    /// default) keeps every byte.
    /// Class-conditional: byte-inert without alpha = 0 pixels; measured
    /// 2026-08-28 at −92..−94 % bytes on a sprite with noisy RGB under
    /// its transparent background (e5/e7/e9).
    pub zero_invisible: bool,
}

impl LosslessVariant {
    /// Build the actual encoder config. `with_effort` first, pinned
    /// knobs after (same re-derivation caveat as [`LossyVariant::build`]).
    #[must_use]
    pub fn build(&self) -> LosslessConfig {
        LosslessConfig::new()
            .with_effort(self.effort)
            .with_mode(self.encoder_mode)
            .with_modular_predictor(self.predictor)
            .with_modular_group_size(self.group_size_shift)
            .with_faster_decoding(self.faster_decoding)
            .with_internal_params(self.internal.params.clone())
            .with_modular_palette_colors(self.palette_colors)
            .with_keep_invisible(!self.zero_invisible)
    }
}

/// A mode-discriminated sweep variant: the cell-level form of "knobs
/// live on the variant that uses them".
#[derive(Clone, Debug)]
pub enum SweepVariant {
    /// Lossy VarDCT cell (carries its resolved distance).
    Lossy(LossyVariant),
    /// Lossless modular cell (no quality axis).
    Lossless(LosslessVariant),
}

/// A built, ready-to-encode config (mirror of the variant split).
#[derive(Clone, Debug)]
pub enum BuiltConfig {
    /// Lossy VarDCT config.
    Lossy(LossyConfig),
    /// Lossless modular config.
    Lossless(LosslessConfig),
}

impl BuiltConfig {
    /// Fail-fast validation via jxl-encoder's own `validate()`.
    pub fn validate(&self) -> Result<(), jxl_encoder::ValidationError> {
        match self {
            Self::Lossy(c) => c.validate(),
            Self::Lossless(c) => c.validate(),
        }
    }
}

impl SweepVariant {
    /// Build the actual encoder config for this variant.
    #[must_use]
    pub fn build(&self) -> BuiltConfig {
        match self {
            Self::Lossy(v) => BuiltConfig::Lossy(v.build()),
            Self::Lossless(v) => BuiltConfig::Lossless(v.build()),
        }
    }
}

// ============================================================================
// Axes
// ============================================================================

/// Concrete values per lossy categorical axis, **most-important value
/// first** (index 0 is the production default; the budget ladder sheds
/// from the end).
#[derive(Clone, Debug)]
pub struct LossyAxes {
    /// Effort levels (floor 3 under the budget ladder).
    pub efforts: Vec<u8>,
    /// Improvements bundles (floor 2: Zenjxl + Libjxl parity).
    pub strategies: Vec<EncoderStrategy>,
    /// Reference / Experimental.
    pub encoder_modes: Vec<EncoderMode>,
    /// Expert internal-params probes (labelled; floor 1 = `"def"`).
    pub internal: Vec<NamedLossyParams>,
    /// Gaborish pin (None = effort default).
    pub gaborish: Vec<Option<bool>>,
    /// EPF levels.
    pub epf_levels: Vec<i8>,
    /// Progressive modes.
    pub progressive: Vec<ProgressiveMode>,
    /// Noise synthesis.
    pub noise: Vec<bool>,
    /// Faster-decoding tiers.
    pub faster_decoding: Vec<u8>,
    /// ANS pin (None = effort default; Some(false) = prefix coding).
    pub ans: Vec<Option<bool>>,
    /// Alpha coding (class-conditional; `vec![AlphaCoding::Lossless]`
    /// everywhere except [`modes_full_alpha`](Self::modes_full_alpha)).
    pub alpha: Vec<AlphaCoding>,
    /// keep_invisible pin (class-conditional; `vec![false]` everywhere
    /// except [`modes_full_alpha`](Self::modes_full_alpha)).
    pub keep_invisible: Vec<bool>,
}

/// Concrete values per lossless categorical axis, most-important first.
/// (`lz77` is deliberately absent — jxl-encoder#69 item 1, genuinely
/// inert for lossless multi-group per the measured 129/129 byte-identical
/// RD-regression. `palette_colors` was ALSO on this list until 2026-07-02
/// — item 2 shipped `dd6b393f` on 2026-06-11 and is a real, strongly
/// content-dependent axis; see [`LosslessVariant::palette_colors`].)
#[derive(Clone, Debug)]
pub struct LosslessAxes {
    /// Effort levels (floor 3 under the budget ladder).
    pub efforts: Vec<u8>,
    /// Reference / Experimental (curated axes use Reference only —
    /// the lossless profile is mode-invariant today).
    pub encoder_modes: Vec<EncoderMode>,
    /// Expert internal-params probes (labelled; floor 1 = `"def"`).
    pub internal: Vec<NamedLosslessParams>,
    /// Forced predictors (None = per-effort selection).
    pub predictors: Vec<Option<u8>>,
    /// Group-size shifts (None = 256 default).
    pub group_size_shifts: Vec<Option<u8>>,
    /// Faster-decoding tiers.
    pub faster_decoding: Vec<u8>,
    /// Palette-transform colour cap overrides. `vec![None]` = default
    /// behavior only (palette detection always on, prior sweep history).
    /// `vec![None, Some(0)]` lets the picker choose per-image — see
    /// [`LosslessVariant::palette_colors`] for why this is a real axis.
    pub palette_colors: Vec<Option<i64>>,
    /// zero_invisible pin (class-conditional; `vec![false]` everywhere
    /// except [`modes_full_alpha`](Self::modes_full_alpha)).
    pub zero_invisible: Vec<bool>,
}

/// The full axis bundle: either or both modes. `None` = that mode is
/// not swept at all (its knob space is structurally absent, not zeroed).
#[derive(Clone, Debug)]
pub struct SweepAxes {
    /// Lossy (VarDCT) axes; cells multiply by the quality grid.
    pub lossy: Option<LossyAxes>,
    /// Lossless (modular) axes; one cell per stratum.
    pub lossless: Option<LosslessAxes>,
}

impl LossyAxes {
    /// The axes that move the lossy rate-distortion front, everything
    /// else at production defaults: effort {7, 5, 9} × strategy
    /// {Zenjxl, Libjxl}.
    #[must_use]
    pub fn rd_core() -> Self {
        Self {
            efforts: vec![7, 5, 9],
            strategies: vec![EncoderStrategy::Zenjxl, EncoderStrategy::Libjxl],
            encoder_modes: vec![EncoderMode::Reference],
            internal: vec![NamedLossyParams::default_probe()],
            gaborish: vec![None],
            epf_levels: vec![-1],
            progressive: vec![ProgressiveMode::Single],
            noise: vec![false],
            faster_decoding: vec![0],
            ans: vec![None],
            alpha: vec![AlphaCoding::Lossless],
            keep_invisible: vec![false],
        }
    }

    /// The alpha-class preset (playbook pattern 10, class-conditional
    /// knobs): [`rd_core`](Self::rd_core) plus the lossy alpha axes —
    /// [`AlphaCoding`] `{Lossless, Quantized(2), Quantized(10),
    /// Squeezed(2), Squeezed(10)}` and `keep_invisible {false, true}`.
    /// Every other mode axis stays at its default: the alpha knobs act on
    /// the modular alpha extra channel, orthogonal to the VarDCT colour
    /// knobs `modes_full` sweeps, so the two presets compose by
    /// intersection at the default stratum rather than by cross product.
    ///
    /// Curated distances: 2 → q = 3 and 10 → q = 15 at 8-bit alpha (the
    /// sample yields in upstream's `with_alpha_distance` docs); 1.0 is
    /// NOT here because it resolves to q = 1 ≡ lossless. Sweep this on an
    /// RGBA corpus only — on Rgb8 input every step is byte-identical to
    /// the default (that IS the off-class half of the two-sided check).
    #[must_use]
    pub fn modes_full_alpha() -> Self {
        let mut axes = Self::rd_core();
        axes.alpha.extend([
            AlphaCoding::Quantized(2.0),
            AlphaCoding::Quantized(10.0),
            AlphaCoding::Squeezed(2.0),
            AlphaCoding::Squeezed(10.0),
        ]);
        axes.keep_invisible.push(true);
        axes
    }

    /// Every user-disableable lossy mode axis on top of
    /// [`rd_core`](Self::rd_core), plus the expert internal-params
    /// probes from the provenance table. Large — pair with
    /// [`SweepBuilder::with_budget`]. The class-conditional alpha axes
    /// are NOT here (RGB corpora would report them inert, correctly) —
    /// see [`modes_full_alpha`](Self::modes_full_alpha).
    #[must_use]
    pub fn modes_full() -> Self {
        let mut axes = Self::rd_core();
        axes.efforts.extend([3, 10]);
        axes.strategies.push(EncoderStrategy::LeanFaster);
        axes.encoder_modes.push(EncoderMode::Experimental);
        axes.gaborish.push(Some(false));
        axes.epf_levels.extend([0, 3]);
        axes.progressive.extend([
            ProgressiveMode::QuantizedAcFullAc,
            ProgressiveMode::Quantized3Pass,
        ]);
        axes.noise.push(true);
        // Tier 4 only: tier 2's lossy-side effect is patches-off, and
        // the patches detector produces nothing on photo-class content
        // (validated inert 0/42 on the harness corpus — the lossless
        // path keeps tier 2, where it forces small groups and fires
        // everywhere).
        axes.faster_decoding.push(4);
        axes.ans.push(Some(false));
        axes.internal.extend(lossy_internal_probes());
        axes
    }

    /// Dense, isolated ladders over the lossy CONTINUOUS knobs — the data
    /// a trained **scalar head** needs (VARIANT_GENERATION pattern 17).
    /// Every categorical axis is pinned to its default; the continuous
    /// axes get dense ladders:
    ///
    /// - the **full effort ladder e1–e10** — effort is the compute dial,
    ///   and `modes_full` only carries `{7,5,9,3,10}` (it skips
    ///   `e4`/`e6`/`e8`); a per-effort cost/quality head needs every
    ///   step, so the gap is filled here. Effort is also the
    ///   [`compute_tier`], so this is the dense *compute* axis too.
    /// - `k_ac_quant` — 8 pts log-≈symmetric around the 0.765 default
    ///   (default omitted; it aliases the default cell).
    /// - `fine_grained_step` — the live values (1, 3).
    ///
    /// Pair with [`SweepBuilder::with_max_deviations`]`(1)` for one
    /// isolated ladder per knob across the quality grid.
    #[must_use]
    pub fn scalar_dense() -> Self {
        let mut internal = vec![NamedLossyParams::default_probe()];
        for (label, v) in [
            ("kaq0.5", 0.5f32),
            ("kaq0.575", 0.575),
            ("kaq0.65", 0.65),
            ("kaq0.7", 0.7),
            ("kaq0.88", 0.88),
            ("kaq1", 1.0),
            ("kaq1.15", 1.15),
            ("kaq1.31", 1.31),
        ] {
            let mut p = LossyInternalParams::default();
            p.k_ac_quant = Some(v);
            internal.push(NamedLossyParams::new(label, p));
        }
        for (label, v) in [("fgs1", 1u8), ("fgs3", 3)] {
            let mut p = LossyInternalParams::default();
            p.fine_grained_step = Some(v);
            internal.push(NamedLossyParams::new(label, p));
        }
        Self {
            // Default 7 first, then the dense ladder (e1–e10 minus 7).
            efforts: vec![7, 1, 2, 3, 4, 5, 6, 8, 9, 10],
            strategies: vec![EncoderStrategy::Zenjxl],
            encoder_modes: vec![EncoderMode::Reference],
            internal,
            gaborish: vec![None],
            epf_levels: vec![-1],
            progressive: vec![ProgressiveMode::Single],
            noise: vec![false],
            faster_decoding: vec![0],
            ans: vec![None],
            alpha: vec![AlphaCoding::Lossless],
            keep_invisible: vec![false],
        }
    }

    /// **P0 main-effects** axes for the JXL lossy knob-space ablation
    /// program (`zenmetrics/docs/JXL_LOSSY_KNOBSPACE_ABLATION_PROGRAM.md`):
    /// the full [`modes_full`](Self::modes_full) lossy knob set — every
    /// user-disableable mode axis plus the expert internal-params probes
    /// (strategy / gaborish / ans / epf / progressive / noise /
    /// faster_decoding / encoder_mode + `k_ac_quant` ladder + entropy
    /// presets + the dct/cfl/chroma/non-align experts) — but over the
    /// **complete `e1..=e9` effort ladder** instead of `modes_full`'s
    /// `{7,5,9,3,10}`. `modes_full` skips `e1/e2/e4/e6/e8`; a knob whose
    /// value is effort-dependent — one that "only pays off at e9", or one
    /// that lets a *low* effort mimic a higher one — is invisible unless
    /// every effort is present, so the ladder is filled in here.
    ///
    /// `e10` is dropped: without jxl-encoder's `butteraugli-loop` feature
    /// it is byte-identical to `e9` on the lossy path (it would only
    /// fingerprint-merge), and `e10..=e12` are the perceptual-loop tier
    /// the program defers.
    ///
    /// Pair with [`SweepBuilder::with_max_deviations`]`(1)`: that yields
    /// the all-defaults cell, the isolated `e1..=e9` effort ladder, and
    /// every single-knob probe at the default effort — the cheap
    /// "which knobs ever win, and at which effort" P0 question, with no
    /// cartesian knob×knob blow-up (those interactions are P1). Lossy-only
    /// by construction at the [`SweepAxes`] level; the modular partition
    /// is a separate program element.
    #[must_use]
    pub fn lossy_dense() -> Self {
        let mut axes = Self::modes_full();
        // Full e1..=e9 ladder. 7 first so it stays index 0 = the
        // zero-deviation (production-default) stratum; the rest fill
        // modes_full's gaps, ordered most-production-relevant-first so the
        // budget ladder (which sheds from the end, floor 3) drops the
        // least-relevant efforts last. (e1..=e9 ALL kept — never skip an
        // effort: a knob may only pay off at a given effort.)
        axes.efforts = vec![7, 5, 9, 3, 8, 6, 4, 2, 1];
        // P2 — code the settled: `progressive` is GRADUATED out of the
        // picker surface. It was NEVER on the RD Pareto front across two
        // independent corpora (local n=12 + the 2026-06-25 Hetzner-fleet
        // n=30 lossy_dense runs — `zenmetrics/benchmarks/jxl_lossy_p0_2026-06-25.md`),
        // which is expected: ProgressiveMode trades bitstream layout for
        // progressive *rendering*, not rate-distortion. The default
        // (`Single`) is already the RD-optimal value, so there is no rule to
        // pick — pin it and drop `prog1`/`prog2` from the swept axes.
        axes.progressive = vec![ProgressiveMode::Single];
        axes
    }
}

/// The curated single-knob lossy internal-params probes (provenance in
/// the module docs table). Each probe deviates in exactly one field so
/// dev-1 strata answer "does this knob matter".
#[must_use]
pub fn lossy_internal_probes() -> Vec<NamedLossyParams> {
    let mut probes = Vec::new();
    // Labels are id tokens: no '-' (the flag separator) or '_' (the
    // token separator) inside a label, or downstream id parsing breaks.
    let mut p = LossyInternalParams::default();
    p.entropy_mul_table = Some(EntropyMulTable::experimental());
    probes.push(NamedLossyParams::new("emulexp", p));

    // try_dct32 is NOT probed: 32×32-class merges never won on the
    // validation corpus at e7 (0/42 byte changes — W44-68/W44-123
    // suppression composes on gated content and 16/64-class merges
    // shadow the rest), so the probe carried no signal. dct16off and
    // dct64off keep the DCT-class coverage; sweep try_dct32 under a
    // Libjxl-strategy stratum when studying the gate interactions.
    for (label, set) in [("dct16off", 16u8), ("dct64off", 64), ("dct4x8off", 48)] {
        let mut p = LossyInternalParams::default();
        match set {
            16 => p.try_dct16 = Some(false),
            64 => p.try_dct64 = Some(false),
            _ => p.try_dct4x8_afv = Some(false),
        }
        probes.push(NamedLossyParams::new(label, p));
    }

    // chromacity_adjustment defaults ON at e7+ and acts per-pixel —
    // live on every content class (unlike the gate-shadowed dct32).
    let mut p = LossyInternalParams::default();
    p.chromacity_adjustment = Some(false);
    probes.push(NamedLossyParams::new("chroma0", p));

    let mut p = LossyInternalParams::default();
    p.non_aligned_eval = Some(false);
    probes.push(NamedLossyParams::new("nonalign0", p));

    let mut p = LossyInternalParams::default();
    p.cfl_two_pass = Some(false);
    probes.push(NamedLossyParams::new("cfl1pass", p));

    let mut p = LossyInternalParams::default();
    p.k_info_loss_mul_base = Some(1.3);
    probes.push(NamedLossyParams::new("kinfo1.3", p));

    // NOTE: `lossy_search_seeds` is deliberately NOT a default probe —
    // it acts inside the butteraugli quality loop, which only exists
    // when jxl-encoder's `butteraugli-loop` feature is compiled in
    // (zenjxl's `__expert` build does not enable it). A knob that is
    // structurally dead under the build config would be a guaranteed
    // inert step. Add it to custom axes only when sweeping a
    // `butteraugli-loop` build.

    let mut p = LossyInternalParams::default();
    p.ans_histogram_strategy_vardct = Some(ANSHistogramStrategy::Fast);
    probes.push(NamedLossyParams::new("ansfast", p));

    // ── SCALAR ladders (dense-sweep program / `--scalar-axes` heads) ──
    // Appended after the categorical probes so the budget ladder (which
    // sheds from the END of the axis) drops the newest, least-validated
    // values first; within the block, nearest-default values come first
    // so core scalar coverage survives the longest.

    // k_ac_quant: the initial-quant-field constant (libjxl `kAcQuant`,
    // default 0.765). jxl-encoder#25: the 0.65 default-flip and its
    // smooth-photo proxy gate are both RULED OUT; learned per-image
    // dispatch via this very override is the remaining sanctioned route,
    // and these cells are its training data. Steps are log-≈symmetric
    // around the default (×0.85, ×1.15, ×0.75, ×1.31), aggressive
    // (coarser-field) end as dense as the refine end per the house sweep
    // discipline. Labels use shortest-roundtrip Display (no trailing
    // zeros) — they are id tokens.
    for (label, v) in [
        ("kaq0.65", 0.65f32),
        ("kaq0.88", 0.88),
        ("kaq0.575", 0.575),
        ("kaq1", 1.0),
    ] {
        let mut p = LossyInternalParams::default();
        p.k_ac_quant = Some(v);
        probes.push(NamedLossyParams::new(label, p));
    }

    // fine_grained_step: search step of the non-aligned 32×32-class AC
    // strategy pass (valid 1..=8; per-effort default 2, 1 at e10).
    // jxl-encoder#43 chunk 2d sweep axis. 1 = the shipped e10 value
    // (W38-2: finer ≠ better — output-affecting both directions);
    // 3 = the smallest LIVE coarser value. 4 and 8 are NOT probed:
    // the consumer's `(cy|cx) % 4 == 0` alignment skip makes every
    // multiple-of-4 step a structural no-op (byte-identical to
    // `non_aligned_eval = false` — the quantization-flattened-knob trap,
    // playbook pattern 10).
    for (label, v) in [("fgs1", 1u8), ("fgs3", 3)] {
        let mut p = LossyInternalParams::default();
        p.fine_grained_step = Some(v);
        probes.push(NamedLossyParams::new(label, p));
    }

    // entropy_mul_table presets beyond experimental(): the two named
    // content-class tables jxl-encoder ships. As raw overrides they
    // apply unconditionally (the production content-aware gates live
    // elsewhere), which is exactly what a cost-model sweep wants.
    let mut p = LossyInternalParams::default();
    p.entropy_mul_table = Some(EntropyMulTable::screenshot_suppressed());
    probes.push(NamedLossyParams::new("emulscreen", p));

    let mut p = LossyInternalParams::default();
    p.entropy_mul_table = Some(EntropyMulTable::high_d_photo_smooth_suppressed());
    probes.push(NamedLossyParams::new("emulsmooth", p));

    probes
}

impl LosslessAxes {
    /// Lossless RD core: the effort ladder {7, 5, 9} at production
    /// defaults. Lossless output is pixel-exact by definition, so
    /// "RD" here is bytes-vs-CPU.
    ///
    /// jxl-encoder#68 (e9+ lossless emitted undecodable bitstreams)
    /// was caught by `sweep_validate`'s roundtrip gate on 2026-06-10
    /// and fixed upstream same-day — two independent causes
    /// (`5eefe5f7` mid-group ref-property stride truncation,
    /// `329f207d` spec-divergent group_id stream numbering). The
    /// harness runs fully green since; the e9 axis value staying put
    /// through the red phase is what forced both root causes out.
    #[must_use]
    pub fn rd_core() -> Self {
        Self {
            efforts: vec![7, 5, 9],
            encoder_modes: vec![EncoderMode::Reference],
            internal: vec![NamedLosslessParams::default_probe()],
            predictors: vec![None],
            group_size_shifts: vec![None],
            faster_decoding: vec![0],
            palette_colors: vec![None],
            zero_invisible: vec![false],
        }
    }

    /// The alpha-class preset: [`rd_core`](Self::rd_core) plus
    /// `zero_invisible {false, true}` (see
    /// [`LosslessVariant::zero_invisible`]). RGBA corpus only.
    #[must_use]
    pub fn modes_full_alpha() -> Self {
        let mut axes = Self::rd_core();
        axes.zero_invisible.push(true);
        axes
    }

    /// Every *live* user-disableable lossless mode axis on top of
    /// [`rd_core`](Self::rd_core), plus the expert internal-params
    /// probes from the provenance table. (lz77 is not consumed by the
    /// lossless multi-group path today — jxl-encoder#69 item 1,
    /// measured genuinely inert — and Experimental mode is
    /// profile-invariant for lossless, so neither is an axis.
    /// `palette_colors` DOES vary output — see
    /// [`LosslessVariant::palette_colors`] — and is included below.)
    #[must_use]
    pub fn modes_full() -> Self {
        let mut axes = Self::rd_core();
        axes.efforts.extend([3, 1]);
        // Predictor probes chosen for proven liveness (validated
        // 2026-06-10): 6 = Weighted (a real alternative selection),
        // 0 = Zero (extreme negative control, ~3× bytes on photos).
        // 5 (Gradient) and 15 (Variable) byte-alias the e7 default.
        axes.predictors.extend([Some(6), Some(0)]);
        axes.group_size_shifts.extend([Some(0), Some(3)]);
        axes.faster_decoding.push(2);
        axes.internal.extend(lossless_internal_probes());
        // Some(0) disables palette detection; None keeps the built-in
        // default (on). Measured 2026-07-02: 5.5× regression from the
        // default on a fine-grid synthetic vs -30..-44% wins on
        // blocky/polygon content elsewhere — genuinely per-image.
        axes.palette_colors.push(Some(0));
        axes
    }

    /// Dense effort ladder (e1–e10) for the lossless compute/bytes scalar
    /// head, everything else default (VARIANT_GENERATION pattern 17).
    /// Lossless pixels are exact, so the scalar of interest is purely
    /// bytes-vs-CPU per effort; effort is also the [`compute_tier`].
    #[must_use]
    pub fn scalar_dense() -> Self {
        Self {
            efforts: vec![7, 1, 2, 3, 4, 5, 6, 8, 9, 10],
            encoder_modes: vec![EncoderMode::Reference],
            internal: vec![NamedLosslessParams::default_probe()],
            predictors: vec![None],
            group_size_shifts: vec![None],
            faster_decoding: vec![0],
            palette_colors: vec![None],
            zero_invisible: vec![false],
        }
    }

    /// Modular picker sweep: the FULL effort ladder `e1..=10` (as
    /// [`scalar_dense`](Self::scalar_dense) — `modes_full` only samples
    /// {1,3,5,7,9}) crossed with EVERY curated internal-params probe
    /// (all 10 from [`lossless_internal_probes`] as of 2026-08-28 — see
    /// that function's doc comment for what's covered and, just as
    /// importantly, what's deliberately excluded and why), the
    /// predictor axis, AND the palette on/off toggle (added 2026-07-02
    /// — genuinely content-dependent, see
    /// [`LosslessVariant::palette_colors`]; a picker trained without it
    /// structurally cannot recover the palette-off optimum on
    /// grid/periodic low-colour content, since every pre-existing cell
    /// used the palette-on default). The jxl-modular picker's real
    /// levers are effort (compute/bytes), the predictor/RCT/tree-search
    /// choice, and palette, so this drops the `group_size`/
    /// `faster_decoding` (decode-speed) cross that `modes_full` carries
    /// — keeping it dense over what the picker actually selects while
    /// satisfying the mandatory coverage (every `e1..=10` + a predictor
    /// probe + the palette toggle). Modular cells ride the q=0
    /// sentinel, so there is no `× q` multiply.
    ///
    /// UNTIL 2026-07-03 this sweep silently used only 2 of the (already)
    /// 6 curated internal-params probes (`.take(2)`, kept just enough to
    /// satisfy the mandatory-coverage gate's `rct`/`wp` token check) —
    /// a real coverage gap relative to the project's __expert policy
    /// ("MLP/research work must exercise the full expert-gated knob
    /// space so knobs can be promoted out of __expert once proven, or
    /// ruled out with evidence instead of never being tried"). Fixed by
    /// using every curated probe.
    #[must_use]
    pub fn modular_dense() -> Self {
        let mut internal = vec![NamedLosslessParams::default_probe()];
        internal.extend(lossless_internal_probes());
        Self {
            efforts: vec![1, 2, 3, 4, 5, 6, 7, 8, 9, 10],
            encoder_modes: vec![EncoderMode::Reference],
            internal,
            predictors: vec![None, Some(6)],
            group_size_shifts: vec![None],
            faster_decoding: vec![0],
            palette_colors: vec![None, Some(0)],
            zero_invisible: vec![false],
        }
    }
}

/// The curated single-knob lossless internal-params probes (provenance
/// in the module docs table). `rct1` uses `Some(1)` — identity-RCT-only
/// — as the override-propagation signal per jxl-encoder#67 (`Some(0)`
/// falls back to GBR_SUBGR, which the default search often picks anyway,
/// so 0-vs-default can be byte-identical by content coincidence).
///
/// Dropped after the 2026-06-10 validation run, each with its reason:
/// - `rct19` (search width 7→19): zero new winners across the 7-image
///   corpus — the probe carried no signal; `rct1` keeps the
///   override-liveness coverage.
/// - `frac065` (`tree_sample_fraction`): at the time the override was
///   not consumed upstream (jxl-encoder#69) — a structurally-dead probe.
///   Upstream consumes it now (`effective_profile`), and 0.65 would
///   still alias the e7 default (values in (0.5, 1.0) stride-quantize to
///   0.5); re-added 2026-08-28 as `frac025` (below) at a distinct
///   stride, harness-verified live (7/8 images differ, +2.6 % mean bytes).
/// - `gatherdedup`: byte-identical to the sort-only path on the whole
///   corpus (the post-`pre_quantize` sort dedup converges to the same
///   surviving set). It REMAINS in the fingerprint (upstream documents
///   content where bytes can differ); it is just not worth a curated
///   axis slot.
///
/// `LosslessInternalParams` has 16 total fields. 3 more are DELIBERATELY
/// excluded here (not oversight): `tree_parallel_max_depth`,
/// `tree_parallel_floor`, `tree_parallel_root_threshold`,
/// `tree_parallel_small_image_fallback` — jxl-encoder's own doc comments
/// confirm these are pure rayon fork/threshold scheduling for tree
/// learning (same resulting tree either way), not output-affecting; the
/// last one is explicitly documented as "intended for sweep harnesses
/// A/B-ing the gate; production callers should leave this None," i.e. a
/// wall-clock knob, not an RD one.
///
/// Added 2026-07-03 (closing a real coverage gap — `modular_dense`'s
/// sweep only exercised `rct1`/`wp5` via `.take(2)`, silently dropping
/// `buckets256`/`props16`/`seeds2`/`lloyd` from ITS OWN already-curated
/// list, and 3 more RD-relevant fields had no probe at all):
/// - `threshold30` (`tree_threshold_base`): jxl-encoder's own
///   `lossless_override_tree_threshold_base` test proves this changes
///   output bytes; never curated before.
/// - `maxsamples8192` (`tree_max_samples_fixed`, paired with
///   `tree_sample_fraction = Some(0.0)` to force the fixed-cap code path
///   — matches jxl-encoder's `lossless_override_tree_max_samples_fixed`
///   test setup exactly): also proven to change output.
/// - `ycocg` (`forced_rct = Some(RctType::YCOCG)`): distinct from
///   `rct1` — `nb_rcts_to_try(1)` narrows the SEARCH to one candidate
///   (which the search still picks, typically GBR_SUBGR), while
///   `forced_rct` skips search entirely and forces a SPECIFIC named
///   colorspace, so the two probes cover genuinely different behavior.
#[must_use]
pub fn lossless_internal_probes() -> Vec<NamedLosslessParams> {
    let mut probes = Vec::new();

    let mut p = LosslessInternalParams::default();
    p.nb_rcts_to_try = Some(1);
    probes.push(NamedLosslessParams::new("rct1", p));

    let mut p = LosslessInternalParams::default();
    p.wp_num_param_sets = Some(5);
    probes.push(NamedLosslessParams::new("wp5", p));

    let mut p = LosslessInternalParams::default();
    p.tree_max_buckets = Some(256);
    probes.push(NamedLosslessParams::new("buckets256", p));

    let mut p = LosslessInternalParams::default();
    p.tree_num_properties = Some(16);
    probes.push(NamedLosslessParams::new("props16", p));

    let mut p = LosslessInternalParams::default();
    p.tree_learn_seeds = Some(2);
    probes.push(NamedLosslessParams::new("seeds2", p));

    let mut p = LosslessInternalParams::default();
    p.lloyd_max_buckets = Some(true);
    probes.push(NamedLosslessParams::new("lloyd", p));

    let mut p = LosslessInternalParams::default();
    p.tree_threshold_base = Some(30.0);
    probes.push(NamedLosslessParams::new("threshold30", p));

    let mut p = LosslessInternalParams::default();
    p.tree_sample_fraction = Some(0.0);
    p.tree_max_samples_fixed = Some(8_192);
    probes.push(NamedLosslessParams::new("maxsamples8192", p));

    let mut p = LosslessInternalParams::default();
    p.forced_rct = Some(RctType::YCOCG);
    probes.push(NamedLosslessParams::new("ycocg", p));

    // #8 item 1: the tree_sample_fraction probe re-added at a value on a
    // DISTINCT stride (stride = ceil(1/f): 0.25 → 4 vs the e7 default
    // 0.5 → 2) with the fixed sample cap disabled so the fraction is what
    // governs the gather (the `maxsamples8192` probe covers the other
    // arm, fraction 0 + fixed cap). 0.25 is the e5 schedule value
    // (jxl-encoder `effort.rs`), not an invented step.
    let mut p = LosslessInternalParams::default();
    p.tree_sample_fraction = Some(0.25);
    p.tree_max_samples_fixed = Some(0);
    probes.push(NamedLosslessParams::new("frac025", p));

    probes
}

impl SweepAxes {
    /// RD-front core for both modes: lossy effort×strategy plus the
    /// lossless effort ladder.
    #[must_use]
    pub fn rd_core() -> Self {
        Self {
            lossy: Some(LossyAxes::rd_core()),
            lossless: Some(LosslessAxes::rd_core()),
        }
    }

    /// Every user-disableable mode axis for both modes (the calibration
    /// mandate). Large — pair with [`SweepBuilder::with_budget`].
    #[must_use]
    pub fn modes_full() -> Self {
        Self {
            lossy: Some(LossyAxes::modes_full()),
            lossless: Some(LosslessAxes::modes_full()),
        }
    }

    /// The alpha-class preset (both modes): the class-conditional alpha
    /// axes over the RD core, everything else at production defaults.
    /// Sweep on an RGBA corpus; on Rgb8 input every non-default cell is
    /// byte-identical to the default stratum by construction (the
    /// off-class half of the two-sided class check).
    #[must_use]
    pub fn modes_full_alpha() -> Self {
        Self {
            lossy: Some(LossyAxes::modes_full_alpha()),
            lossless: Some(LosslessAxes::modes_full_alpha()),
        }
    }

    /// Dense isolated scalar ladders for both modes (pattern 17): the
    /// full effort ladder for each, plus lossy `k_ac_quant` /
    /// `fine_grained_step`. Pair with
    /// [`SweepBuilder::with_max_deviations`]`(1)`.
    #[must_use]
    pub fn scalar_dense() -> Self {
        Self {
            lossy: Some(LossyAxes::scalar_dense()),
            lossless: Some(LosslessAxes::scalar_dense()),
        }
    }

    /// P0 main-effects axes for the JXL lossy knob-space ablation program:
    /// the full lossy knob set over the `e1..=e9` ladder
    /// ([`LossyAxes::lossy_dense`]), **lossy-only** — no modular cells, as
    /// the modular/lossless partition is a separate program element. Pair
    /// with [`SweepBuilder::with_max_deviations`]`(1)` for the cheap
    /// "which knobs ever win, and at which effort" P0 question.
    #[must_use]
    pub fn lossy_dense() -> Self {
        Self {
            lossy: Some(LossyAxes::lossy_dense()),
            lossless: None,
        }
    }

    /// Modular counterpart to [`lossy_dense`](Self::lossy_dense): the full
    /// lossless (modular) mode cross (`e1..=e10` × predictors), **modular-only**
    /// — no lossy `vd-` cells (the lossy ablation owns those). This is the
    /// jxl-modular picker's sweep: it satisfies that picker's mandatory coverage
    /// (e1..=e10 + a predictor probe) without dragging the lossy cross or its
    /// q-grid multiply — lossless cells ride the q=0 sentinel, so the cell count
    /// is just the modular cross (no `× q`).
    #[must_use]
    pub fn modular_dense() -> Self {
        Self {
            lossy: None,
            lossless: Some(LosslessAxes::modular_dense()),
        }
    }
}

mod builder;
pub use builder::*;

#[cfg(test)]
mod tests;
