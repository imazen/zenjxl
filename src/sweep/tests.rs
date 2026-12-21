#[test]
fn cell_ids_roundtrip_to_their_variants() {
    // Grammar-totality gate (playbook pattern 7): every id the
    // planner emits — canonical AND alias spellings, both modes,
    // q- and d-grids — parses back to a variant whose fingerprint
    // is IDENTICAL. Renderer and parser move in lockstep.
    use super::*;
    let mut checked = 0usize;
    for (axes, grid) in [
        (SweepAxes::rd_core(), QualityGrid::Step5),
        (
            SweepAxes::modes_full(),
            QualityGrid::ExplicitQuality(vec![10.0, 85.0]),
        ),
        (
            SweepAxes::rd_core(),
            QualityGrid::ExplicitDistance(vec![0.5, 8.5]),
        ),
    ] {
        let plan = SweepBuilder::new(axes, grid).plan();
        for cell in &plan.cells {
            for id in core::iter::once(&cell.id).chain(cell.aliases.iter()) {
                let v = variant_from_cell_id(id).unwrap_or_else(|e| panic!("{id}: {e}"));
                assert_eq!(
                    fingerprint(&v),
                    cell.fingerprint,
                    "fingerprint drift for {id}"
                );
                checked += 1;
            }
        }
    }
    assert!(
        checked > 50,
        "grammar coverage suspiciously thin: {checked}"
    );
}

#[test]
fn malformed_and_non_self_describing_ids_error() {
    use super::*;
    for bad in [
        "vd-e7_custom#1a2b_def_q85", // content-hashed bundle
        "vd-e7_zen_nolabel_q85",     // unknown registry label
        "vd-e7_zen_def",             // missing quality token
        "mod-e7_def-warp",           // unknown flag
        "px-e7_zen_def_q85",         // unknown mode prefix
    ] {
        assert!(
            variant_from_cell_id(bad).is_err(),
            "{bad:?} must be rejected"
        );
    }
}

#[test]
fn scalar_dense_fills_effort_ladder_isolated() {
    use super::*;
    let plan = SweepBuilder::new(
        SweepAxes::scalar_dense(),
        QualityGrid::ExplicitQuality(vec![50.0]),
    )
    .with_max_deviations(1)
    .plan();
    // Isolation: main-effects only — one clean ladder per knob.
    assert!(
        plan.cells.iter().all(|c| c.deviations <= 1),
        "scalar_dense + max_deviations(1) must be main-effects only"
    );
    // Dense effort: the FULL e1..=e10 ladder is present — the
    // e4/e6/e8 that modes_full skips are filled in for the scalar
    // head + compute axis.
    let mut efforts: Vec<u8> = plan
        .cells
        .iter()
        .map(|c| compute_tier(&c.variant))
        .collect();
    efforts.sort_unstable();
    efforts.dedup();
    for e in 1..=10u8 {
        assert!(efforts.contains(&e), "scalar_dense missing effort e{e}");
    }
}

#[test]
fn lossy_dense_is_lossy_only_main_effects_over_full_effort_ladder() {
    use super::*;
    let plan = SweepBuilder::new(
        SweepAxes::lossy_dense(),
        QualityGrid::ExplicitQuality(vec![30.0, 85.0]),
    )
    .with_max_deviations(1)
    .plan();
    assert!(!plan.cells.is_empty(), "lossy_dense must emit cells");
    // Lossy-only: the modular partition is a separate program element.
    assert!(
        plan.cells
            .iter()
            .all(|c| matches!(c.variant, SweepVariant::Lossy(_))),
        "lossy_dense must emit no modular cells"
    );
    // Main-effects only under max_deviations(1) — no knob×knob cross.
    assert!(
        plan.cells.iter().all(|c| c.deviations <= 1),
        "lossy_dense + max_deviations(1) must be main-effects only"
    );
    // The full e1..=e9 ladder is present (modes_full skips e1/2/4/6/8);
    // e10 is NOT (it byte-aliases e9 without butteraugli-loop).
    let mut efforts: Vec<u8> = plan
        .cells
        .iter()
        .map(|c| compute_tier(&c.variant))
        .collect();
    efforts.sort_unstable();
    efforts.dedup();
    for e in 1..=9u8 {
        assert!(efforts.contains(&e), "lossy_dense missing effort e{e}");
    }
    assert!(
        !efforts.contains(&10),
        "lossy_dense must not carry e10 (byte-aliases e9 without buttloop)"
    );
    // The mode + expert probes ride along as single deviations.
    assert!(
        plan.cells.iter().any(|c| c.id.contains("_libjxl_")),
        "lossy_dense must include the libjxl strategy probe"
    );
    assert!(
        plan.cells.iter().any(|c| c.id.contains("kaq")),
        "lossy_dense must include the k_ac_quant ladder probes"
    );
    // progressive GRADUATED out (P2: never RD-competitive on 2 corpora);
    // the default Single is pinned, so no prog1/prog2 cells.
    assert!(
        !plan
            .cells
            .iter()
            .any(|c| c.id.contains("-prog1") || c.id.contains("-prog2")),
        "lossy_dense must not sweep progressive (coded as settled)"
    );
}

#[test]
fn compute_tier_equals_effort() {
    use super::*;
    let mk = |e: u8| {
        SweepVariant::Lossless(LosslessVariant {
            effort: e,
            encoder_mode: EncoderMode::Reference,
            internal: NamedLosslessParams::default_probe(),
            predictor: None,
            group_size_shift: None,
            faster_decoding: 0,
            palette_colors: None,
            zero_invisible: false,
        })
    };
    assert_eq!(compute_tier(&mk(3)), 3);
    assert!(compute_tier(&mk(9)) > compute_tier(&mk(3)));
}

#[test]
fn with_compute_limit_caps_effort_and_reports() {
    use super::*;
    let unlimited = SweepBuilder::new(
        SweepAxes::modes_full(),
        QualityGrid::ExplicitQuality(vec![75.0]),
    )
    .plan();
    let limited = SweepBuilder::new(
        SweepAxes::modes_full(),
        QualityGrid::ExplicitQuality(vec![75.0]),
    )
    .with_compute_limit(5)
    .plan();
    assert!(!limited.cells.is_empty(), "e ≤ 5 cells must survive");
    assert!(
        limited.cells.len() < unlimited.cells.len(),
        "compute limit must drop the e>5 (e7/e9/e10) cells"
    );
    assert!(
        limited.cells.iter().all(|c| compute_tier(&c.variant) <= 5),
        "no cell may exceed e5 under with_compute_limit(5)"
    );
    assert!(
        !limited.compute_tier_skipped.is_empty(),
        "dropped e>5 cells must be reported, never silently capped"
    );
}

use super::*;

fn tiny_lossy_axes() -> LossyAxes {
    LossyAxes {
        efforts: vec![7],
        strategies: vec![EncoderStrategy::Zenjxl],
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

fn tiny_axes() -> SweepAxes {
    SweepAxes {
        lossy: Some(tiny_lossy_axes()),
        lossless: None,
    }
}

#[test]
fn low_q_calibration_plateau_dedupes() {
    // The generic-quality calibration table maps every q <= 20 to
    // native quality 5.0 → distance 8.5: five grid points, one cell.
    let plan = SweepBuilder::new(
        tiny_axes(),
        QualityGrid::ExplicitQuality(vec![1.0, 5.0, 10.0, 15.0, 20.0]),
    )
    .plan();
    assert_eq!(plan.cells.len(), 1, "cells: {:?}", plan.cells);
    assert_eq!(plan.duplicates_merged, 4);
    assert_eq!(plan.cells[0].aliases.len(), 4);
}

#[test]
fn quality_and_distance_spellings_alias() {
    let d = resolve_distance_for_quality(85.0);
    let via_q = SweepBuilder::new(tiny_axes(), QualityGrid::ExplicitQuality(vec![85.0])).plan();
    let via_d = SweepBuilder::new(tiny_axes(), QualityGrid::ExplicitDistance(vec![d])).plan();
    assert_eq!(via_q.cells[0].fingerprint, via_d.cells[0].fingerprint);
    // The quality spelling records its grid point; the distance
    // spelling has none.
    assert_eq!(via_q.cells[0].quality, Some(85.0));
    assert_eq!(via_d.cells[0].quality, None);
}

#[test]
fn queue_is_main_effects_first() {
    let mut axes = SweepAxes::rd_core();
    axes.lossy.as_mut().unwrap().noise = vec![false, true];
    let plan = SweepBuilder::new(axes, QualityGrid::ExplicitQuality(vec![50.0, 85.0])).plan();

    // The very first cell is the lossy production-default stratum.
    assert_eq!(plan.cells[0].deviations, 0);
    assert!(
        plan.cells[0].id.starts_with("vd-e7_zen_def"),
        "first cell must be the default stratum, got {}",
        plan.cells[0].id
    );
    // Deviations are non-decreasing along the queue.
    assert!(
        plan.cells
            .windows(2)
            .all(|w| w[1].deviations >= w[0].deviations),
        "queue must be priority-ordered"
    );
    // Quality ascends within the leading default stratum.
    assert!(plan.cells[0].quality.unwrap() < plan.cells[1].quality.unwrap());
    // The lossless default stratum is present at deviation 0.
    assert!(
        plan.cells
            .iter()
            .any(|c| c.deviations == 0 && c.id.starts_with("mod-e7_def")),
        "lossless default stratum missing"
    );
}

#[test]
fn lossless_cells_have_no_quality_axis() {
    let axes = SweepAxes {
        lossy: None,
        lossless: Some(LosslessAxes::rd_core()),
    };
    let plan = SweepBuilder::new(axes, QualityGrid::Step5).plan();
    // 3 efforts, no q multiplication.
    assert_eq!(plan.cells.len(), 3);
    assert!(plan.cells.iter().all(|c| c.quality.is_none()));
}

#[test]
fn plan_is_deterministic() {
    let a = SweepBuilder::new(SweepAxes::rd_core(), QualityGrid::Step5).plan();
    let b = SweepBuilder::new(SweepAxes::rd_core(), QualityGrid::Step5).plan();
    assert_eq!(a.cells.len(), b.cells.len());
    for (x, y) in a.cells.iter().zip(&b.cells) {
        assert_eq!(x.id, y.id);
        assert_eq!(x.fingerprint, y.fingerprint);
    }
}

#[test]
fn modes_full_covers_the_scalar_axes() {
    let axes = SweepAxes::modes_full();
    let lossy = axes.lossy.as_ref().unwrap();
    assert!(lossy.epf_levels.contains(&0) && lossy.epf_levels.contains(&3));
    assert!(lossy.faster_decoding.contains(&4));
    assert!(lossy.internal.iter().any(|p| p.label == "emulexp"));
    // Labels are id tokens: '-' is the flag separator and '_' the
    // token separator, so neither may appear inside a label.
    for p in lossy.internal.iter().map(|p| p.label.as_str()).chain(
        axes.lossless
            .as_ref()
            .unwrap()
            .internal
            .iter()
            .map(|p| p.label.as_str()),
    ) {
        assert!(
            !p.contains('-') && !p.contains('_'),
            "label {p} contains an id-separator character"
        );
    }
    // lossy_search_seeds must NOT be a default probe: it is dead
    // without jxl-encoder's `butteraugli-loop` feature, and a
    // structurally-dead knob is a guaranteed inert step.
    assert!(
        lossy
            .internal
            .iter()
            .all(|p| p.params.lossy_search_seeds.is_none()),
        "lossy_search_seeds probe present but dead under this build"
    );
    assert!(
        lossy
            .internal
            .iter()
            .any(|p| p.params.k_info_loss_mul_base == Some(1.3)),
        "kinfo1.3 probe missing"
    );
    // SCALAR ladders (dense-sweep program): k_ac_quant 4 steps,
    // fine_grained_step 2 live steps, 3 entropy_mul presets.
    let kaq: alloc::vec::Vec<f32> = lossy
        .internal
        .iter()
        .filter_map(|p| p.params.k_ac_quant)
        .collect();
    assert_eq!(
        kaq,
        vec![0.65, 0.88, 0.575, 1.0],
        "k_ac_quant scalar ladder drifted"
    );
    let fgs: alloc::vec::Vec<u8> = lossy
        .internal
        .iter()
        .filter_map(|p| p.params.fine_grained_step)
        .collect();
    assert_eq!(fgs, vec![1, 3], "fine_grained_step scalar ladder drifted");
    assert!(
        fgs.iter().all(|s| (1..=8).contains(s) && s % 4 != 0),
        "fine_grained_step probes must be in 1..=8 and never a \
         multiple of 4 (structurally dead — non_aligned pass skips \
         every (cy|cx) % 4 == 0 position)"
    );
    assert_eq!(
        lossy
            .internal
            .iter()
            .filter(|p| p.params.entropy_mul_table.is_some())
            .count(),
        3,
        "entropy_mul_table preset probes: emulexp + emulscreen + emulsmooth"
    );
    let ll = axes.lossless.as_ref().unwrap();
    assert!(
        ll.internal
            .iter()
            .any(|p| p.params.nb_rcts_to_try == Some(1)),
        "rct1 probe (jxl-encoder#67 signal) missing"
    );
    assert!(
        ll.predictors.contains(&Some(6)) && ll.predictors.contains(&Some(0)),
        "live predictor probes (Weighted/Zero) missing"
    );
    // Internal probe labels must be unique (they are id tokens).
    let mut seen = alloc::collections::BTreeSet::new();
    for p in &lossy.internal {
        assert!(seen.insert(p.label.clone()), "dup lossy label {}", p.label);
    }
    let mut seen = alloc::collections::BTreeSet::new();
    for p in &ll.internal {
        assert!(
            seen.insert(p.label.clone()),
            "dup lossless label {}",
            p.label
        );
    }
}

#[test]
fn cell_ids_are_unique_across_modes_full() {
    // Single-quality grid keeps this fast while preserving every
    // stratum spelling (the id-collision surface).
    let plan = SweepBuilder::new(
        SweepAxes::modes_full(),
        QualityGrid::ExplicitQuality(vec![85.0]),
    )
    .plan();
    let mut seen = alloc::collections::BTreeSet::new();
    for cell in &plan.cells {
        assert!(seen.insert(cell.id.clone()), "duplicate id {}", cell.id);
        for a in &cell.aliases {
            assert!(seen.insert(a.clone()), "duplicate alias id {a}");
        }
    }
}

#[test]
fn scalar_ladder_values_have_distinct_fingerprints_and_ids() {
    // Every scalar probe (k_ac_quant ladder, fine_grained_step,
    // entropy_mul presets) must produce a fingerprint distinct from
    // the default stratum AND from every other probe at the same
    // (effort, strategy, q) — dedup must not over-merge distinct
    // scalar values. The fields are hashed (`opt_f32(k_ac_quant)`,
    // `opt_u8(fine_grained_step)`, the 12 table floats), so this
    // pins the contract.
    let base = |internal: NamedLossyParams| LossyVariant {
        distance: 1.0,
        effort: 7,
        strategy: EncoderStrategy::Zenjxl,
        encoder_mode: EncoderMode::Reference,
        internal,
        gaborish: None,
        epf_level: -1,
        progressive: ProgressiveMode::Single,
        noise: false,
        faster_decoding: 0,
        ans: None,
        alpha: AlphaCoding::Lossless,
        keep_invisible: false,
    };
    let mut fps = alloc::collections::BTreeMap::new();
    let mut ids = alloc::collections::BTreeSet::new();
    for probe in core::iter::once(NamedLossyParams::default_probe()).chain(lossy_internal_probes())
    {
        let v = base(probe);
        let id = v.base_id();
        assert!(ids.insert(id.clone()), "duplicate probe id {id}");
        let fp = fingerprint(&SweepVariant::Lossy(v));
        if let Some(prev) = fps.insert(fp, id.clone()) {
            panic!("fingerprint collision between {prev} and {id}");
        }
    }
    // 1 default + 9 categorical (emulexp, dct16off, dct64off,
    // dct4x8off, chroma0, nonalign0, cfl1pass, kinfo1.3, ansfast)
    // + 4 kaq + 2 fgs + 2 emul presets.
    assert_eq!(fps.len(), 18, "probe registry size drifted");
    // And the parser round-trips each scalar probe exactly (the
    // resolve_verified contract: id → variant → identical fp).
    for (fp, id) in &fps {
        let cell_id = format!("{id}_q85");
        let mut v = match variant_from_cell_id(&cell_id).unwrap() {
            SweepVariant::Lossy(v) => v,
            SweepVariant::Lossless(_) => unreachable!(),
        };
        v.distance = 1.0; // pin back to the probe distance
        assert_eq!(
            fingerprint(&SweepVariant::Lossy(v)),
            *fp,
            "parser/renderer drift for {id}"
        );
    }
}

#[test]
fn gather_dedup_phase3_changes_identity_but_shares_compute() {
    // The harness verifies byte equality with both table implementations.
    let mut a = LosslessVariant {
        effort: 7,
        encoder_mode: EncoderMode::Reference,
        internal: NamedLosslessParams::default_probe(),
        predictor: None,
        group_size_shift: None,
        faster_decoding: 0,
        palette_colors: None,
        zero_invisible: false,
    };
    let mut b = a.clone();
    a.internal.params.gather_dedup = Some(true);
    b.internal.params.gather_dedup = Some(true);
    b.internal.params.gather_dedup_phase3 = Some(true);
    assert_ne!(
        fingerprint(&SweepVariant::Lossless(a.clone())),
        fingerprint(&SweepVariant::Lossless(b.clone()))
    );
    assert_eq!(
        encode_fingerprint(&SweepVariant::Lossless(a.clone())),
        encode_fingerprint(&SweepVariant::Lossless(b))
    );
    // Negative control: gather_dedup itself IS hashed (bytes differ
    // from the sort-only path per upstream docs).
    let mut c = a.clone();
    c.internal.params.gather_dedup = None;
    assert_ne!(
        fingerprint(&SweepVariant::Lossless(a)),
        fingerprint(&SweepVariant::Lossless(c))
    );
}

#[test]
fn every_internal_override_changes_sweep_identity() {
    macro_rules! check {
        ($id:literal, $mode:ident; $($field:ident = $value:expr),+ $(,)?) => {
            let base = variant_from_cell_id($id).unwrap();
            $(
                let mut variant = base.clone();
                let SweepVariant::$mode(v) = &mut variant else { unreachable!() };
                v.internal.params.$field = Some($value);
                assert_ne!(fingerprint(&variant), fingerprint(&base), stringify!($field));
            )+
        };
    }
    check!("vd-e7_zen_def_d1", Lossy;
        try_dct16 = false,
        try_dct32 = false,
        try_dct64 = false,
        try_dct4x8_afv = false,
        fine_grained_step = 1,
        k_info_loss_mul_base = 1.2,
        entropy_mul_table = EntropyMulTable::reference(),
        cfl_two_pass = false,
        cfl_keep_best = false,
        chromacity_adjustment = false,
        patch_ref_tree_learning = true,
        non_aligned_eval = false,
        enhanced_clustering_vardct = true,
        ans_histogram_strategy_vardct = ANSHistogramStrategy::Fast,
        k_ac_quant = 0.765,
        lossy_search_seeds = 2,
    );
    check!("mod-e7_def", Lossless;
        nb_rcts_to_try = 7,
        forced_rct = RctType(1),
        wp_num_param_sets = 0,
        forced_wp_mode = 1,
        tree_max_buckets = 256,
        tree_num_properties = 16,
        tree_threshold_base = 30.0,
        tree_sample_fraction = 0.25,
        tree_max_samples_fixed = 8192,
        use_streaming_dedup = true,
        gather_dedup = true,
        tree_learn_seeds = 2,
        lloyd_max_buckets = true,
        gather_dedup_phase3 = true,
        tree_parallel_max_depth = 2,
        tree_parallel_floor = 8192,
        tree_parallel_root_threshold = 4096,
        tree_parallel_small_image_fallback = false,
    );
}

#[test]
fn search_bound_knobs_change_fingerprint() {
    // The zenjpeg TrellisSpeedMode lesson: search-effort knobs are
    // output-affecting until proven otherwise — they must be hashed.
    let base = LosslessVariant {
        effort: 10,
        encoder_mode: EncoderMode::Reference,
        internal: NamedLosslessParams::default_probe(),
        predictor: None,
        group_size_shift: None,
        faster_decoding: 0,
        palette_colors: None,
        zero_invisible: false,
    };
    let mut seeded = base.clone();
    seeded.internal.params.tree_learn_seeds = Some(1);
    assert_ne!(
        fingerprint(&SweepVariant::Lossless(base)),
        fingerprint(&SweepVariant::Lossless(seeded))
    );
}

#[test]
fn alpha_axes_are_hashed_spelled_and_parsed() {
    // Class-conditional axes (pattern 10): every arm must be a
    // distinct identity AND compute fingerprint (they change bytes
    // on alpha input — measured 2026-08-28), round-trip through the
    // id grammar, and build the upstream setters they claim.
    let base = |alpha: AlphaCoding, keep_invisible: bool| LossyVariant {
        distance: 1.0,
        effort: 7,
        strategy: EncoderStrategy::Zenjxl,
        encoder_mode: EncoderMode::Reference,
        internal: NamedLossyParams::default_probe(),
        gaborish: None,
        epf_level: -1,
        progressive: ProgressiveMode::Single,
        noise: false,
        faster_decoding: 0,
        ans: None,
        alpha,
        keep_invisible,
    };
    let arms = [
        (AlphaCoding::Lossless, false, "vd-e7_zen_def"),
        (AlphaCoding::Quantized(2.0), false, "vd-e7_zen_def-ad2"),
        (AlphaCoding::Quantized(10.0), false, "vd-e7_zen_def-ad10"),
        (AlphaCoding::Squeezed(2.0), false, "vd-e7_zen_def-asq2"),
        (AlphaCoding::Squeezed(10.0), false, "vd-e7_zen_def-asq10"),
        (AlphaCoding::Lossless, true, "vd-e7_zen_def-keepinv"),
        (
            AlphaCoding::Squeezed(2.0),
            true,
            "vd-e7_zen_def-asq2-keepinv",
        ),
    ];
    let mut fps = alloc::collections::BTreeSet::new();
    let mut efps = alloc::collections::BTreeSet::new();
    for (alpha, keep, id) in arms {
        let v = base(alpha, keep);
        assert_eq!(v.base_id(), id);
        let cfg = v.build();
        let (d, sq) = alpha.setters();
        assert_eq!(cfg.alpha_distance(), d);
        assert_eq!(cfg.alpha_squeeze(), sq);
        assert!(fps.insert(fingerprint(&SweepVariant::Lossy(v.clone()))));
        assert!(efps.insert(encode_fingerprint(&SweepVariant::Lossy(v.clone()))));
        let parsed = match variant_from_cell_id(&format!("{id}_d1")).unwrap() {
            SweepVariant::Lossy(p) => p,
            SweepVariant::Lossless(_) => unreachable!(),
        };
        assert_eq!(parsed.alpha, alpha, "{id}");
        assert_eq!(parsed.keep_invisible, keep, "{id}");
        assert_eq!(
            fingerprint(&SweepVariant::Lossy(parsed)),
            fingerprint(&SweepVariant::Lossy(v)),
            "parser/renderer drift for {id}"
        );
    }
    // Lossless zero_invisible: same three properties.
    let ll = |zero_invisible: bool| LosslessVariant {
        effort: 7,
        encoder_mode: EncoderMode::Reference,
        internal: NamedLosslessParams::default_probe(),
        predictor: None,
        group_size_shift: None,
        faster_decoding: 0,
        palette_colors: None,
        zero_invisible,
    };
    assert_eq!(ll(true).base_id(), "mod-e7_def-zeroinv");
    assert_ne!(
        fingerprint(&SweepVariant::Lossless(ll(false))),
        fingerprint(&SweepVariant::Lossless(ll(true)))
    );
    assert_ne!(
        encode_fingerprint(&SweepVariant::Lossless(ll(false))),
        encode_fingerprint(&SweepVariant::Lossless(ll(true)))
    );
    match variant_from_cell_id("mod-e7_def-zeroinv").unwrap() {
        SweepVariant::Lossless(p) => assert!(p.zero_invisible),
        SweepVariant::Lossy(_) => unreachable!(),
    }
}

#[test]
fn alpha_axes_carry_no_neutral_spelling() {
    // Pattern 10, first lie: `Quantized(d ≤ 1.0)` is q = 1 at 8-bit
    // alpha — byte-identical to Lossless (measured 2026-08-28). No
    // preset may curate it, and the alpha axes must be confined to
    // the alpha-class preset (an RGB corpus would report them inert).
    let quantizer_8bit = |d: f32| (0.025f32 * d * 0.35 * 1.1 * 163.84).floor() as u32;
    assert_eq!(quantizer_8bit(1.0), 1, "d=1 is the neutral spelling");
    assert_eq!(quantizer_8bit(2.0), 3);
    assert_eq!(quantizer_8bit(10.0), 15);
    let alpha = SweepAxes::modes_full_alpha();
    let lossy = alpha.lossy.as_ref().unwrap();
    assert_eq!(lossy.alpha[0], AlphaCoding::Lossless, "default first");
    assert!(lossy.alpha.len() >= 5 && lossy.keep_invisible == vec![false, true]);
    for a in &lossy.alpha {
        if let AlphaCoding::Quantized(d) | AlphaCoding::Squeezed(d) = *a {
            assert!(quantizer_8bit(d) > 1, "{a:?} is a neutral no-op spelling");
        }
    }
    assert_eq!(
        alpha.lossless.as_ref().unwrap().zero_invisible,
        vec![false, true]
    );
    for preset in [
        SweepAxes::rd_core(),
        SweepAxes::modes_full(),
        SweepAxes::scalar_dense(),
        SweepAxes::lossy_dense(),
        SweepAxes::modular_dense(),
    ] {
        if let Some(l) = &preset.lossy {
            assert_eq!(l.alpha, vec![AlphaCoding::Lossless]);
            assert_eq!(l.keep_invisible, vec![false]);
        }
        if let Some(ll) = &preset.lossless {
            assert_eq!(ll.zero_invisible, vec![false]);
        }
    }
    // The alpha preset's dev≤1 strata are exactly the alpha steps
    // over the RD core, and every id is grammar-total.
    let plan = SweepBuilder::new(alpha, QualityGrid::ExplicitQuality(vec![85.0])).plan();
    let dev1: Vec<&str> = plan
        .cells
        .iter()
        .filter(|c| c.deviations == 1)
        .map(|c| c.id.as_str())
        .collect();
    for want in [
        "vd-e7_zen_def-ad2_q85",
        "vd-e7_zen_def-ad10_q85",
        "vd-e7_zen_def-asq2_q85",
        "vd-e7_zen_def-asq10_q85",
        "vd-e7_zen_def-keepinv_q85",
        "mod-e7_def-zeroinv",
    ] {
        assert!(dev1.contains(&want), "{want} missing from {dev1:?}");
    }
    for c in &plan.cells {
        let v = variant_from_cell_id(&c.id).unwrap();
        assert_eq!(fingerprint(&v), c.fingerprint, "{}", c.id);
    }
    assert!(
        plan.invalid_skipped.is_empty(),
        "{:?}",
        plan.invalid_skipped
    );
}

#[test]
fn invalid_internal_params_are_reported_not_lost() {
    let mut axes = tiny_axes();
    let mut bad = LossyInternalParams::default();
    bad.k_ac_quant = Some(-1.0); // rejected by upstream validate()
    axes.lossy.as_mut().unwrap().internal = vec![NamedLossyParams::new("bad", bad)];
    let plan = SweepBuilder::new(axes, QualityGrid::ExplicitQuality(vec![75.0])).plan();
    assert!(plan.cells.is_empty());
    assert_eq!(plan.invalid_skipped.len(), 1);
    assert!(plan.invalid_skipped[0].contains("bad"));
}

#[test]
fn non_positive_distance_is_reported_not_lost() {
    let plan = SweepBuilder::new(tiny_axes(), QualityGrid::ExplicitDistance(vec![0.0, 1.0])).plan();
    assert_eq!(plan.cells.len(), 1);
    assert_eq!(plan.invalid_skipped.len(), 1);
    assert!(plan.invalid_skipped[0].ends_with("_d0"));
}

#[test]
fn budget_ladder_collapses_lossy_mode_axes_first_and_reports() {
    let mut axes = SweepAxes::rd_core();
    {
        let lossy = axes.lossy.as_mut().unwrap();
        lossy.ans = vec![None, Some(false)];
        lossy.noise = vec![false, true];
        lossy.epf_levels = vec![-1, 0];
    }
    let unbudgeted = SweepBuilder::new(axes.clone(), QualityGrid::Step5).plan();
    let budget = unbudgeted.cells.len() / 4;
    let plan = SweepBuilder::new(axes, QualityGrid::Step5)
        .with_budget(budget)
        .plan();
    assert!(plan.cells.len() <= budget);
    assert!(!plan.dropped.is_empty());
    assert_eq!(plan.dropped[0].axis, "lossy.ans");
    assert!(!plan.over_budget);
    for d in &plan.dropped {
        assert!(!d.dropped.is_empty(), "drop report must list values");
    }
}

#[test]
fn q_coarsening_keeps_endpoints_and_floor() {
    let pts = QualityGrid::Step5.points();
    let coarse = super::builder::coarsen_keep_endpoints(&pts);
    assert_eq!(coarse.first(), pts.first());
    assert_eq!(coarse.last(), pts.last());
    assert!(coarse.len() >= 11);
}

#[test]
fn over_budget_reports_rather_than_samples() {
    // Impossible budget: 1 cell. Ladder exhausts, flag set, plan
    // complete.
    let plan = SweepBuilder::new(SweepAxes::rd_core(), QualityGrid::Step5)
        .with_budget(1)
        .plan();
    assert!(plan.over_budget);
    assert!(plan.cells.len() > 1, "nothing may be silently sampled away");
}

#[test]
fn encodes_math() {
    let plan =
        SweepBuilder::new(tiny_axes(), QualityGrid::ExplicitQuality(vec![50.0, 80.0])).plan();
    assert_eq!(plan.encodes(50, 4), plan.cells.len() * 200);
}

#[test]
fn progressive_ids_preserve_precision_and_frequency_modes() {
    use super::*;
    let mut seen = alloc::collections::BTreeSet::new();
    for (suffix, mode) in [
        ("prog1", ProgressiveMode::QuantizedAcFullAc),
        ("prog2", ProgressiveMode::Quantized3Pass),
        ("spectral", ProgressiveMode::Spectral),
        ("salience", ProgressiveMode::SalienceSpectral),
    ] {
        let base = format!("vd-e7_zen_def-{suffix}");
        let variant = variant_from_cell_id(&format!("{base}_q85")).unwrap();
        let SweepVariant::Lossy(v) = &variant else {
            panic!("expected lossy cell");
        };
        assert_eq!(v.progressive, mode);
        assert_eq!(v.base_id(), base);
        assert!(seen.insert(fingerprint(&variant)));
    }
}
