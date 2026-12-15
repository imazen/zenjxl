use super::*;

// ============================================================================
// Quality grid
// ============================================================================

/// Quality grids per the sweep discipline. Low-q density is never below
/// high-q density. Applies to lossy cells only.
#[derive(Clone, Debug)]
pub enum QualityGrid {
    /// q ∈ {1, 5, 10, …, 100} — the 21-point floor for benchmarks and
    /// anchor tables.
    Step5,
    /// Step 5 through q65, step 2 from q70 — the training-density grid
    /// (31 points).
    TrainingDense,
    /// Caller-provided generic-quality points (kept in the given order,
    /// deduplicated).
    ExplicitQuality(Vec<f32>),
    /// Caller-provided butteraugli distances (kept in the given order,
    /// deduplicated). Cells from this grid have
    /// [`SweepCell::quality`]` == None`; the distance lives on the
    /// variant.
    ExplicitDistance(Vec<f32>),
}

impl QualityGrid {
    /// Materialize the grid points as `(generic_q, resolved_distance)`.
    /// Generic-q grids resolve through [`resolve_distance_for_quality`]
    /// (the same chain the encoder runs).
    #[must_use]
    pub fn points(&self) -> Vec<(Option<f32>, f32)> {
        let qs: Vec<f32> = match self {
            Self::Step5 => {
                let mut v = vec![1.0];
                v.extend((1..=20).map(|i| (i * 5) as f32));
                v
            }
            Self::TrainingDense => {
                let mut v = vec![1.0];
                v.extend((1..=13).map(|i| (i * 5) as f32)); // 5..=65
                v.extend((35..=50).map(|i| (i * 2) as f32)); // 70..=100
                v
            }
            Self::ExplicitQuality(pts) => dedup_keep_order(pts),
            Self::ExplicitDistance(pts) => {
                return dedup_keep_order(pts)
                    .into_iter()
                    .map(|d| (None, d))
                    .collect();
            }
        };
        qs.into_iter()
            .map(|q| (Some(q), resolve_distance_for_quality(q)))
            .collect()
    }
}

fn dedup_keep_order(pts: &[f32]) -> Vec<f32> {
    let mut v = Vec::new();
    for &p in pts {
        if !v.contains(&p) {
            v.push(p);
        }
    }
    v
}

// ============================================================================
// Plan output
// ============================================================================

/// One encode cell: a fully-described variant (lossy cells carry their
/// resolved distance; lossless cells have no quality axis).
#[derive(Clone, Debug)]
pub struct SweepCell {
    /// Stable human-readable id (mode/effort/strategy/internal tokens +
    /// deviation flags + `_q…`/`_d…` for lossy cells).
    pub id: String,
    /// The variant to encode with.
    pub variant: SweepVariant,
    /// The generic-quality grid point, when the cell came from a
    /// generic-quality grid. `None` for lossless cells and
    /// [`QualityGrid::ExplicitDistance`] cells.
    pub quality: Option<f32>,
    /// Resolved native settings and explicit expert choices.
    pub fingerprint: u64,
    /// Encode deduplication key for a fixed input and encode job.
    /// Verified scheduling aliases share this key. See [`encode_fingerprint`].
    pub encode_fingerprint: u64,
    /// Ids of candidate cells merged into this one (identical
    /// fingerprints).
    pub aliases: Vec<String>,
    /// How many axes deviate from the default stratum of the cell's
    /// mode (index 0 of every axis). 0 = the production-default cell;
    /// 1 = a main-effect probe; ≥2 = interaction combos. Cells are
    /// emitted in ascending order.
    pub deviations: u8,
}

impl SweepCell {
    /// Build the actual encoder config for this cell.
    #[must_use]
    pub fn build(&self) -> BuiltConfig {
        self.variant.build()
    }
}

/// A mode axis collapsed by the budget ladder.
#[derive(Clone, Debug)]
pub struct DroppedAxis {
    /// Axis name (`"lossy.ans"`, `"lossless.predictors"`, …).
    pub axis: &'static str,
    /// The values kept (Debug-rendered).
    pub kept: String,
    /// The values dropped (Debug-rendered).
    pub dropped: Vec<String>,
}

/// The finite, auditable sweep plan.
#[derive(Clone, Debug)]
pub struct SweepPlan {
    /// Deduplicated encode cells, main-effects-first.
    pub cells: Vec<SweepCell>,
    /// Stratum/cell ids rejected by jxl-encoder `validate()` (or by a
    /// non-positive resolved distance).
    pub invalid_skipped: Vec<String>,
    /// Cell ids dropped because their [`compute_tier`] (the effort level)
    /// exceeded the [`SweepBuilder::with_compute_limit`] budget — the
    /// explicit no-silent-caps report for the compute constraint (empty
    /// when no limit was set).
    pub compute_tier_skipped: Vec<String>,
    /// Mode axes collapsed to fit the budget — the explicit
    /// no-silent-caps report.
    pub dropped: Vec<DroppedAxis>,
    /// Candidate cells merged by fingerprint identity.
    pub duplicates_merged: usize,
    /// How many times the quality grid was uniformly coarsened.
    pub q_coarsenings: u32,
    /// The budget could not be met even after the full reduction
    /// ladder. The plan is complete (nothing was sampled away); the
    /// caller decides whether to spend or cut axes manually.
    pub over_budget: bool,
}

impl SweepPlan {
    /// Total encodes when this plan runs over a corpus: cells × images ×
    /// size buckets.
    #[must_use]
    pub fn encodes(&self, images: usize, size_buckets: usize) -> usize {
        self.cells.len() * images * size_buckets
    }
}

// ============================================================================
// Compute-resource tier
// ============================================================================

/// Compute-cost tier of a variant (higher = more CPU per encode). Used
/// by [`SweepBuilder::with_compute_limit`] to bound a sweep by compute
/// budget, and public so the fleet and pickers can constrain candidates
/// the same way (cf. zenavif `auto_tune`'s speed range). For JPEG XL the
/// tier **is the effort level** (1–10) — the single dial that drives the
/// per-effort encoder schedules — for both lossy and lossless, so
/// `with_compute_limit(5)` is literally "sweep `e ≤ 5`".
#[must_use]
pub fn compute_tier(variant: &SweepVariant) -> u8 {
    match variant {
        SweepVariant::Lossy(v) => v.effort,
        SweepVariant::Lossless(v) => v.effort,
    }
}

// ============================================================================
// Builder
// ============================================================================

/// Builds a [`SweepPlan`] from axes × quality grid under an optional
/// encode-cell budget.
#[derive(Clone, Debug)]
pub struct SweepBuilder {
    axes: SweepAxes,
    grid: QualityGrid,
    budget: Option<usize>,
    compute_limit: Option<u8>,
    max_deviations: Option<u8>,
}

impl SweepBuilder {
    /// New builder over the given axes and quality grid (the grid
    /// applies to lossy cells only).
    #[must_use]
    pub fn new(axes: SweepAxes, grid: QualityGrid) -> Self {
        Self {
            axes,
            grid,
            budget: None,
            compute_limit: None,
            max_deviations: None,
        }
    }

    /// Cap the number of (deduplicated) cells. The reduction ladder
    /// collapses lossy mode axes lowest-tier-first (ans,
    /// faster_decoding, noise, progressive, epf, gaborish,
    /// encoder_modes, internal probes, strategies to a floor of 2),
    /// then the lossless axes (faster_decoding, group size,
    /// predictors, encoder_modes, internal probes), then
    /// coarsens the quality grid (uniformly, endpoints kept, ≥ 11
    /// points). Efforts are never reduced below their rd_core floor of
    /// 3. Every reduction is recorded.
    #[must_use]
    pub fn with_budget(mut self, max_cells: usize) -> Self {
        self.budget = Some(max_cells);
        self
    }

    /// Constrain the plan to cells whose [`compute_tier`] (the effort
    /// level) is `<= max_tier`, dropping the more expensive cells
    /// (recorded in [`SweepPlan::compute_tier_skipped`], never silently).
    /// For JPEG XL this is exactly "sweep `e <= max_tier`" — the dense
    /// effort ladder in [`SweepAxes::scalar_dense`] stays, capped at the
    /// budget. Composes with [`with_budget`](Self::with_budget) (compute
    /// filter first, then the budget ladder reduces the survivors).
    #[must_use]
    pub fn with_compute_limit(mut self, max_tier: u8) -> Self {
        self.compute_limit = Some(max_tier);
        self
    }

    /// Keep only cells within `max_deviations` axes of their mode's
    /// default stratum. `1` = main-effects only (the default cell plus
    /// every single-axis probe, no interaction combos) — the
    /// isolated-axis regime a trained **scalar head** trains on. Pair
    /// with [`SweepAxes::scalar_dense`] for dense per-knob response
    /// curves without the cartesian blow-up of the full cross.
    #[must_use]
    pub fn with_max_deviations(mut self, max_deviations: u8) -> Self {
        self.max_deviations = Some(max_deviations);
        self
    }

    /// Cross + apply the user constraints (compute-tier limit, then
    /// deviation scope). Returns `(cells, invalid_skipped,
    /// duplicates_merged, compute_tier_skipped)`.
    fn build_cells(
        &self,
        axes: &SweepAxes,
        q_points: &[(Option<f32>, f32)],
    ) -> (Vec<SweepCell>, Vec<String>, usize, Vec<String>) {
        let (mut cells, invalid_skipped, duplicates_merged) = cross(axes, q_points);
        let mut compute_tier_skipped = Vec::new();
        if let Some(max_tier) = self.compute_limit {
            cells.retain(|c| {
                if compute_tier(&c.variant) <= max_tier {
                    true
                } else {
                    compute_tier_skipped.push(c.id.clone());
                    false
                }
            });
        }
        if let Some(max_dev) = self.max_deviations {
            cells.retain(|c| c.deviations <= max_dev);
        }
        (
            cells,
            invalid_skipped,
            duplicates_merged,
            compute_tier_skipped,
        )
    }

    /// Build the plan.
    #[must_use]
    pub fn plan(&self) -> SweepPlan {
        let mut axes = self.axes.clone();
        let mut q_points = self.grid.points();
        let mut dropped = Vec::new();
        let mut q_coarsenings = 0u32;
        let mut over_budget = false;

        loop {
            let (cells, invalid_skipped, duplicates_merged, compute_tier_skipped) =
                self.build_cells(&axes, &q_points);

            let within = match self.budget {
                None => true,
                Some(b) => cells.len() <= b,
            };
            if within {
                return SweepPlan {
                    cells,
                    invalid_skipped,
                    compute_tier_skipped,
                    dropped,
                    duplicates_merged,
                    q_coarsenings,
                    over_budget,
                };
            }

            // Reduction ladder, one step per iteration.
            if let Some(d) = collapse_one_axis(&mut axes) {
                // Coalesce repeated single-value drops of the same axis.
                if let Some(last) = dropped.last_mut()
                    && last.axis == d.axis
                {
                    last.dropped.extend(d.dropped);
                    last.kept = d.kept;
                    continue;
                }
                dropped.push(d);
                continue;
            }
            if q_points.len() > 11 {
                q_points = coarsen_keep_endpoints(&q_points);
                q_coarsenings += 1;
                continue;
            }

            // Nothing left to reduce: report rather than sample.
            over_budget = true;
            let (cells, invalid_skipped, duplicates_merged, compute_tier_skipped) =
                self.build_cells(&axes, &q_points);
            return SweepPlan {
                cells,
                invalid_skipped,
                compute_tier_skipped,
                dropped,
                duplicates_merged,
                q_coarsenings,
                over_budget,
            };
        }
    }
}

fn collapse<T: core::fmt::Debug + Clone>(
    name: &'static str,
    v: &mut Vec<T>,
    floor: usize,
) -> Option<DroppedAxis> {
    // Shed ONE value per ladder step — the last (lowest-priority)
    // entry — so the budget is approached from above instead of
    // overshot by whole-axis removals. Axis vecs are ordered
    // most-important-first.
    if v.len() <= floor {
        return None;
    }
    let dropped = vec![format!("{:?}", v[v.len() - 1])];
    v.truncate(v.len() - 1);
    let kept = v
        .iter()
        .map(|x| format!("{x:?}"))
        .collect::<Vec<_>>()
        .join(", ");
    Some(DroppedAxis {
        axis: name,
        kept,
        dropped,
    })
}

fn collapse_named<T: Clone>(
    name: &'static str,
    v: &mut Vec<T>,
    floor: usize,
    label: impl Fn(&T) -> String,
) -> Option<DroppedAxis> {
    if v.len() <= floor {
        return None;
    }
    let dropped = vec![label(&v[v.len() - 1])];
    v.truncate(v.len() - 1);
    let kept = v.iter().map(&label).collect::<Vec<_>>().join(", ");
    Some(DroppedAxis {
        axis: name,
        kept,
        dropped,
    })
}

/// Collapse the lowest-tier multi-valued axis to its floor, lossy axes
/// first (they multiply by the quality grid, so they dominate the cell
/// count), then lossless. Efforts have a floor of 3 (the rd_core
/// ladder); strategies a floor of 2 (Zenjxl + Libjxl parity).
fn collapse_one_axis(axes: &mut SweepAxes) -> Option<DroppedAxis> {
    if let Some(lossy) = axes.lossy.as_mut() {
        let d = collapse("lossy.ans", &mut lossy.ans, 1)
            .or_else(|| collapse("lossy.faster_decoding", &mut lossy.faster_decoding, 1))
            .or_else(|| collapse("lossy.noise", &mut lossy.noise, 1))
            .or_else(|| collapse("lossy.progressive", &mut lossy.progressive, 1))
            .or_else(|| collapse("lossy.epf_levels", &mut lossy.epf_levels, 1))
            .or_else(|| collapse("lossy.gaborish", &mut lossy.gaborish, 1))
            .or_else(|| collapse("lossy.encoder_modes", &mut lossy.encoder_modes, 1))
            // Alpha axes shed after the colour-side mode axes: in the
            // alpha-class preset they are the point of the sweep, and in
            // every other preset they are already single-valued.
            .or_else(|| collapse("lossy.keep_invisible", &mut lossy.keep_invisible, 1))
            .or_else(|| collapse("lossy.alpha", &mut lossy.alpha, 1))
            .or_else(|| {
                collapse_named("lossy.internal", &mut lossy.internal, 1, |p| {
                    p.label.clone()
                })
            })
            .or_else(|| collapse("lossy.strategies", &mut lossy.strategies, 2))
            .or_else(|| collapse("lossy.efforts", &mut lossy.efforts, 3));
        if d.is_some() {
            return d;
        }
    }
    if let Some(ll) = axes.lossless.as_mut() {
        let d = collapse("lossless.faster_decoding", &mut ll.faster_decoding, 1)
            .or_else(|| collapse("lossless.group_size_shifts", &mut ll.group_size_shifts, 1))
            .or_else(|| collapse("lossless.predictors", &mut ll.predictors, 1))
            .or_else(|| collapse("lossless.encoder_modes", &mut ll.encoder_modes, 1))
            .or_else(|| {
                collapse_named("lossless.internal", &mut ll.internal, 1, |p| {
                    p.label.clone()
                })
            })
            // Shed near-last: measured 2026-07-02 as a genuinely high-value,
            // content-dependent axis (5.5x swing on grid content, -30..-44%
            // on blocky/polygon content) — protect it ahead of predictors/
            // group_size/faster_decoding under budget pressure.
            .or_else(|| collapse("lossless.palette_colors", &mut ll.palette_colors, 1))
            .or_else(|| collapse("lossless.zero_invisible", &mut ll.zero_invisible, 1))
            .or_else(|| collapse("lossless.efforts", &mut ll.efforts, 3));
        if d.is_some() {
            return d;
        }
    }
    None
}

/// Drop every second interior point (endpoints kept).
pub(super) fn coarsen_keep_endpoints(points: &[(Option<f32>, f32)]) -> Vec<(Option<f32>, f32)> {
    let last = points.len() - 1;
    points
        .iter()
        .enumerate()
        .filter(|(i, _)| *i == 0 || *i == last || i % 2 == 0)
        .map(|(_, &p)| p)
        .collect()
}

// ============================================================================
// Cross product
// ============================================================================

fn strategy_token(s: &EncoderStrategy) -> alloc::borrow::Cow<'static, str> {
    match s {
        EncoderStrategy::Libjxl => "libjxl",
        EncoderStrategy::LeanFaster => "lean",
        EncoderStrategy::Zenjxl => "zen",
        EncoderStrategy::Aggressive => "aggr",
        EncoderStrategy::Custom(_) => "custom",
        other => return alloc::borrow::Cow::Owned(format!("other{other:?}")),
    }
    .into()
}

impl LossyVariant {
    /// Base id (no quality token): `vd-e{eff}_{strategy}_{internal}` +
    /// '-'-joined deviation flags.
    pub(super) fn base_id(&self) -> String {
        let mut s = format!(
            "vd-e{}_{}_{}",
            self.effort,
            strategy_token(&self.strategy),
            self.internal.label
        );
        if let EncoderStrategy::Custom(c) = &self.strategy {
            // Compact content hash keeps custom-bundle ids unique
            // without leaking the whole Debug dump into every row.
            let mut h = Fingerprint::new();
            h.write(format!("{c:?}").as_bytes());
            s.push_str(&format!("#{:04x}", h.finish() & 0xffff));
        }
        if self.encoder_mode == EncoderMode::Experimental {
            s.push_str("-exp");
        }
        match self.gaborish {
            None => {}
            Some(true) => s.push_str("-gab1"),
            Some(false) => s.push_str("-gab0"),
        }
        if self.epf_level != -1 {
            s.push_str(&format!("-epf{}", self.epf_level));
        }
        match self.progressive {
            ProgressiveMode::Single => {}
            ProgressiveMode::QuantizedAcFullAc => s.push_str("-prog1"),
            ProgressiveMode::Quantized3Pass => s.push_str("-prog2"),
            ProgressiveMode::Spectral => s.push_str("-spectral"),
            ProgressiveMode::SalienceSpectral => s.push_str("-salience"),
            other => s.push_str(&format!("-prog{other:?}")),
        }
        if self.noise {
            s.push_str("-noise");
        }
        if self.faster_decoding != 0 {
            s.push_str(&format!("-fd{}", self.faster_decoding));
        }
        match self.ans {
            None => {}
            Some(true) => s.push_str("-ans1"),
            Some(false) => s.push_str("-ans0"),
        }
        match self.alpha {
            AlphaCoding::Lossless => {}
            AlphaCoding::Quantized(d) => s.push_str(&format!("-ad{d}")),
            AlphaCoding::Squeezed(d) => s.push_str(&format!("-asq{d}")),
        }
        if self.keep_invisible {
            s.push_str("-keepinv");
        }
        s
    }
}

impl LosslessVariant {
    /// Base id: `mod-e{eff}_{internal}` + '-'-joined deviation flags.
    pub(super) fn base_id(&self) -> String {
        let mut s = format!("mod-e{}_{}", self.effort, self.internal.label);
        if self.encoder_mode == EncoderMode::Experimental {
            s.push_str("-exp");
        }
        if let Some(p) = self.predictor {
            s.push_str(&format!("-pred{p}"));
        }
        if let Some(g) = self.group_size_shift {
            s.push_str(&format!("-gss{g}"));
        }
        if self.faster_decoding != 0 {
            s.push_str(&format!("-fd{}", self.faster_decoding));
        }
        if let Some(pc) = self.palette_colors {
            s.push_str(&format!("-pal{pc}"));
        }
        if self.zero_invisible {
            s.push_str("-zeroinv");
        }
        s
    }
}

/// One enumerated stratum with its queue-ordering keys.
struct Entry {
    variant: SweepVariant,
    base_id: String,
    deviations: u8,
    mode_rank: u8,
    idx_sum: usize,
    seq: usize,
}

/// Cross axes × quality points into deduplicated, priority-ordered
/// cells.
fn cross(
    axes: &SweepAxes,
    q_points: &[(Option<f32>, f32)],
) -> (Vec<SweepCell>, Vec<String>, usize) {
    let mut entries: Vec<Entry> = Vec::new();
    let mut invalid: Vec<String> = Vec::new();
    let mut seq = 0usize;

    // Pass 1: enumerate strata with per-axis value indices. Lossy
    // stratum validity is distance-independent, so it is checked once
    // per stratum at a probe distance; non-positive grid distances are
    // reported per-point below.
    if let Some(lossy) = &axes.lossy {
        for (ei, &effort) in lossy.efforts.iter().enumerate() {
            for (si, strategy) in lossy.strategies.iter().enumerate() {
                for (mi, &encoder_mode) in lossy.encoder_modes.iter().enumerate() {
                    for (ii, internal) in lossy.internal.iter().enumerate() {
                        for (gi, &gaborish) in lossy.gaborish.iter().enumerate() {
                            for (pi, &epf_level) in lossy.epf_levels.iter().enumerate() {
                                for (ri, &progressive) in lossy.progressive.iter().enumerate() {
                                    for (ni, &noise) in lossy.noise.iter().enumerate() {
                                        for (fi, &faster_decoding) in
                                            lossy.faster_decoding.iter().enumerate()
                                        {
                                            for (ai, &ans) in lossy.ans.iter().enumerate() {
                                                for (li, &alpha) in lossy.alpha.iter().enumerate() {
                                                    for (ki, &keep_invisible) in
                                                        lossy.keep_invisible.iter().enumerate()
                                                    {
                                                        let idxs = [
                                                            ei, si, mi, ii, gi, pi, ri, ni, fi, ai,
                                                            li, ki,
                                                        ];
                                                        let v = LossyVariant {
                                                            distance: 1.0, // probe; per-cell below
                                                            effort,
                                                            strategy: strategy.clone(),
                                                            encoder_mode,
                                                            internal: internal.clone(),
                                                            gaborish,
                                                            epf_level,
                                                            progressive,
                                                            noise,
                                                            faster_decoding,
                                                            ans,
                                                            alpha,
                                                            keep_invisible,
                                                        };
                                                        let base_id = v.base_id();
                                                        if v.build().validate().is_err() {
                                                            invalid.push(base_id);
                                                            continue;
                                                        }
                                                        entries.push(Entry {
                                                            variant: SweepVariant::Lossy(v),
                                                            base_id,
                                                            deviations: idxs
                                                                .iter()
                                                                .filter(|&&x| x != 0)
                                                                .count()
                                                                as u8,
                                                            mode_rank: 0,
                                                            idx_sum: idxs.iter().sum(),
                                                            seq,
                                                        });
                                                        seq += 1;
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    if let Some(ll) = &axes.lossless {
        for (ei, &effort) in ll.efforts.iter().enumerate() {
            for (mi, &encoder_mode) in ll.encoder_modes.iter().enumerate() {
                for (ii, internal) in ll.internal.iter().enumerate() {
                    for (pi, &predictor) in ll.predictors.iter().enumerate() {
                        for (gi, &group_size_shift) in ll.group_size_shifts.iter().enumerate() {
                            for (fi, &faster_decoding) in ll.faster_decoding.iter().enumerate() {
                                for (pci, &palette_colors) in ll.palette_colors.iter().enumerate() {
                                    for (zi, &zero_invisible) in
                                        ll.zero_invisible.iter().enumerate()
                                    {
                                        let idxs = [ei, mi, ii, pi, gi, fi, pci, zi];
                                        let v = LosslessVariant {
                                            effort,
                                            encoder_mode,
                                            internal: internal.clone(),
                                            predictor,
                                            group_size_shift,
                                            faster_decoding,
                                            palette_colors,
                                            zero_invisible,
                                        };
                                        let base_id = v.base_id();
                                        if v.build().validate().is_err() {
                                            invalid.push(base_id);
                                            continue;
                                        }
                                        entries.push(Entry {
                                            variant: SweepVariant::Lossless(v),
                                            base_id,
                                            deviations: idxs.iter().filter(|&&x| x != 0).count()
                                                as u8,
                                            mode_rank: 1,
                                            idx_sum: idxs.iter().sum(),
                                            seq,
                                        });
                                        seq += 1;
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    // Main effects before interactions; lossy before lossless within a
    // deviation class; milder deviations before extreme ones; nested
    // order as the deterministic tie-break.
    entries.sort_by_key(|e| (e.deviations, e.mode_rank, e.idx_sum, e.seq));

    // Pass 2: expand quality (lossy only) ascending within each stratum
    // and dedupe by resolved fingerprint. Keep-first means the merged
    // cell carries the highest-priority spelling; later aliases record
    // the exotic ones.
    let mut cells: Vec<SweepCell> = Vec::new();
    let mut by_fingerprint: BTreeMap<u64, usize> = BTreeMap::new();
    let mut merged = 0usize;

    let mut push = |cell_variant: SweepVariant,
                    id: String,
                    quality: Option<f32>,
                    deviations: u8,
                    cells: &mut Vec<SweepCell>,
                    merged: &mut usize| {
        let (fp, efp) = fingerprints(&cell_variant);
        if let Some(&idx) = by_fingerprint.get(&fp) {
            cells[idx].aliases.push(id);
            *merged += 1;
        } else {
            by_fingerprint.insert(fp, cells.len());
            cells.push(SweepCell {
                id,
                variant: cell_variant,
                quality,
                fingerprint: fp,
                encode_fingerprint: efp,
                aliases: Vec::new(),
                deviations,
            });
        }
    };

    for e in &entries {
        match &e.variant {
            SweepVariant::Lossy(v) => {
                for &(generic_q, distance) in q_points {
                    let q_token = match generic_q {
                        Some(q) => format!("_q{q}"),
                        None => format!("_d{distance}"),
                    };
                    let id = format!("{}{}", e.base_id, q_token);
                    if !(distance > 0.0 && distance.is_finite()) {
                        invalid.push(id);
                        continue;
                    }
                    let mut cv = v.clone();
                    cv.distance = distance;
                    push(
                        SweepVariant::Lossy(cv),
                        id,
                        generic_q,
                        e.deviations,
                        &mut cells,
                        &mut merged,
                    );
                }
            }
            SweepVariant::Lossless(v) => {
                push(
                    SweepVariant::Lossless(v.clone()),
                    e.base_id.clone(),
                    None,
                    e.deviations,
                    &mut cells,
                    &mut merged,
                );
            }
        }
    }
    (cells, invalid, merged)
}

// ============================================================================
// Byte-identity fingerprint
// ============================================================================
// Cell-id grammar: the stable identity contract (playbook pattern 7)
// ============================================================================

/// Reconstruct the [`SweepVariant`] a plan cell id denotes — including
/// the trailing quality/distance token, since a lossy variant carries
/// its resolved distance.
///
/// Grammar (see `LossyVariant::base_id` / `LosslessVariant::base_id`,
/// which this parser must mirror in lockstep — the
/// `cell_ids_roundtrip_to_their_variants` test enforces totality over
/// everything the planner emits):
///
/// ```text
/// lossy    = vd-e<u8>_<strategy>_<label>[-flag…](_q<f32> | _d<f32>)
/// lossless = mod-e<u8>_<label>[-flag…]
/// strategy = libjxl | lean | zen | aggr        (custom#… errors)
/// lossy flags    = exp | gab0 | gab1 | epf<i8> | prog1 | prog2 | spectral | salience
///                | noise | fd<u8> | ans0 | ans1
///                | ad<f32> | asq<f32> | keepinv          (alpha class)
/// lossless flags = exp | pred<u8> | gss<u8> | fd<u8> | pal<i64>
///                | zeroinv                               (alpha class)
/// ```
///
/// Internal-params labels resolve through the curated probe registries
/// (`lossy_internal_probes` / `lossless_internal_probes`, plus `"def"`)
/// — a label not in the registry errors, as do `custom#…` strategy
/// bundles (content-hashed, not self-describing). `_q` tokens resolve
/// distance through [`resolve_distance_for_quality`], the same chain
/// the planner used. Numbers render via `Display` (lossless), so the
/// reconstruction is exact; consumers carrying the cell fingerprint
/// should verify `fingerprint(&variant)` equals it after parsing.
pub fn variant_from_cell_id(id: &str) -> Result<SweepVariant, String> {
    if id.contains('#') {
        return Err(format!(
            "cell id {id:?} carries a content-hashed custom bundle and is not self-describing"
        ));
    }
    if let Some(rest) = id.strip_prefix("vd-e") {
        let mut toks = rest.splitn(3, '_');
        let (Some(eff_s), Some(strat_s), Some(tail)) = (toks.next(), toks.next(), toks.next())
        else {
            return Err(format!("lossy id {id:?} missing tokens"));
        };
        let effort: u8 = eff_s
            .parse()
            .map_err(|e| format!("bad effort in {id:?}: {e}"))?;
        let strategy = match strat_s {
            "libjxl" => EncoderStrategy::Libjxl,
            "lean" => EncoderStrategy::LeanFaster,
            "zen" => EncoderStrategy::Zenjxl,
            "aggr" => EncoderStrategy::Aggressive,
            other => return Err(format!("unknown strategy token {other:?} in {id:?}")),
        };
        // tail = label[-flags…][_q<q> | _d<d>] — but splitn(3, '_') keeps
        // the q/d token inside `tail`; split it back off.
        let (flags_part, q_part) = match tail.rsplit_once('_') {
            Some((f, q)) if q.starts_with('q') || q.starts_with('d') => (f, Some(q)),
            _ => (tail, None),
        };
        let Some(q_tok) = q_part else {
            return Err(format!("lossy id {id:?} missing _q/_d quality token"));
        };
        let distance = if let Some(q) = q_tok.strip_prefix('q') {
            let q: f32 = q.parse().map_err(|e| format!("bad q in {id:?}: {e}"))?;
            resolve_distance_for_quality(q)
        } else if let Some(d) = q_tok.strip_prefix('d') {
            d.parse()
                .map_err(|e| format!("bad distance in {id:?}: {e}"))?
        } else {
            return Err(format!("bad quality token {q_tok:?} in {id:?}"));
        };
        let mut parts = flags_part.split('-');
        let label = parts.next().unwrap_or_default();
        let internal = lossy_params_by_label(label)
            .ok_or_else(|| format!("internal-params label {label:?} not in the registry"))?;
        let mut v = LossyVariant {
            distance,
            effort,
            strategy,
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
        for f in parts {
            match f {
                "exp" => v.encoder_mode = EncoderMode::Experimental,
                "gab1" => v.gaborish = Some(true),
                "gab0" => v.gaborish = Some(false),
                "prog1" => v.progressive = ProgressiveMode::QuantizedAcFullAc,
                "prog2" => v.progressive = ProgressiveMode::Quantized3Pass,
                "spectral" => v.progressive = ProgressiveMode::Spectral,
                "salience" => v.progressive = ProgressiveMode::SalienceSpectral,
                "noise" => v.noise = true,
                "ans1" => v.ans = Some(true),
                "ans0" => v.ans = Some(false),
                "keepinv" => v.keep_invisible = true,
                f if f.starts_with("asq") => {
                    v.alpha = AlphaCoding::Squeezed(
                        f[3..]
                            .parse()
                            .map_err(|e| format!("bad asq in {id:?}: {e}"))?,
                    );
                }
                f if f.starts_with("ad") => {
                    v.alpha = AlphaCoding::Quantized(
                        f[2..]
                            .parse()
                            .map_err(|e| format!("bad ad in {id:?}: {e}"))?,
                    );
                }
                f if f.starts_with("epf") => {
                    v.epf_level = f[3..]
                        .parse()
                        .map_err(|e| format!("bad epf in {id:?}: {e}"))?;
                }
                f if f.starts_with("fd") => {
                    v.faster_decoding = f[2..]
                        .parse()
                        .map_err(|e| format!("bad fd in {id:?}: {e}"))?;
                }
                other => return Err(format!("unknown lossy flag {other:?} in {id:?}")),
            }
        }
        Ok(SweepVariant::Lossy(v))
    } else if let Some(rest) = id.strip_prefix("mod-e") {
        let mut toks = rest.splitn(2, '_');
        let (Some(eff_s), Some(tail)) = (toks.next(), toks.next()) else {
            return Err(format!("lossless id {id:?} missing tokens"));
        };
        let effort: u8 = eff_s
            .parse()
            .map_err(|e| format!("bad effort in {id:?}: {e}"))?;
        let mut parts = tail.split('-');
        let label = parts.next().unwrap_or_default();
        let internal = lossless_params_by_label(label)
            .ok_or_else(|| format!("internal-params label {label:?} not in the registry"))?;
        let mut v = LosslessVariant {
            effort,
            encoder_mode: EncoderMode::Reference,
            internal,
            predictor: None,
            group_size_shift: None,
            faster_decoding: 0,
            palette_colors: None,
            zero_invisible: false,
        };
        for f in parts {
            match f {
                "exp" => v.encoder_mode = EncoderMode::Experimental,
                "zeroinv" => v.zero_invisible = true,
                f if f.starts_with("pred") => {
                    v.predictor = Some(
                        f[4..]
                            .parse()
                            .map_err(|e| format!("bad pred in {id:?}: {e}"))?,
                    );
                }
                f if f.starts_with("gss") => {
                    v.group_size_shift = Some(
                        f[3..]
                            .parse()
                            .map_err(|e| format!("bad gss in {id:?}: {e}"))?,
                    );
                }
                f if f.starts_with("fd") => {
                    v.faster_decoding = f[2..]
                        .parse()
                        .map_err(|e| format!("bad fd in {id:?}: {e}"))?;
                }
                f if f.starts_with("pal") => {
                    v.palette_colors = Some(
                        f[3..]
                            .parse()
                            .map_err(|e| format!("bad pal in {id:?}: {e}"))?,
                    );
                }
                other => return Err(format!("unknown lossless flag {other:?} in {id:?}")),
            }
        }
        Ok(SweepVariant::Lossless(v))
    } else {
        Err(format!(
            "cell id {id:?} is neither a vd- (lossy) nor mod- (lossless) id"
        ))
    }
}

/// Registry lookup: the curated lossy probe labels plus `"def"`.
#[must_use]
pub fn lossy_params_by_label(label: &str) -> Option<NamedLossyParams> {
    if label == "def" {
        return Some(NamedLossyParams::default_probe());
    }
    lossy_internal_probes()
        .into_iter()
        .find(|p| p.label == label)
}

/// Registry lookup: the curated lossless probe labels plus `"def"`.
#[must_use]
pub fn lossless_params_by_label(label: &str) -> Option<NamedLosslessParams> {
    if label == "def" {
        return Some(NamedLosslessParams::default_probe());
    }
    lossless_internal_probes()
        .into_iter()
        .find(|p| p.label == label)
}

// ============================================================================

/// Fingerprint of the resolved native config and explicit expert overrides.
///
/// The native state is shared with the zencodec operating-point adapter.
/// This key assumes the same input raster, native default color, absent job
/// metadata, and the thread and memory policy used by the native config.
/// An explicit expert override carries identity even when it picks the
/// default value. Labels and generic-quality spellings carry no identity.
#[must_use]
pub fn fingerprint(variant: &SweepVariant) -> u64 {
    fingerprints(variant).0
}

/// Encode deduplication key for a fixed input and encode job.
///
/// Starts from the same resolved native state as [`fingerprint`].
/// Scheduling-only tree settings and the gather table implementation
/// preserve their verified compute aliases. Other expert requests are
/// retained conservatively, including settings that may be inert on a
/// particular image or effort. See `examples/sweep_validate.rs`.
#[must_use]
pub fn encode_fingerprint(variant: &SweepVariant) -> u64 {
    fingerprints(variant).1
}

fn fingerprints(variant: &SweepVariant) -> (u64, u64) {
    match variant {
        SweepVariant::Lossy(variant) => {
            let config = variant.build();
            let mut hash =
                ResolvedState::VarDct(&config, variant.keep_invisible).fingerprint(None, None);
            hash_lossy_overrides(&mut hash, &variant.internal.params);
            let digest = hash.finish();
            (digest, digest)
        }
        SweepVariant::Lossless(variant) => {
            let config = variant.build();
            let mut hash =
                ResolvedState::Modular(&config, !variant.zero_invisible).fingerprint(None, None);
            let p = &variant.internal.params;
            hash_lossless_overrides(&mut hash, p);
            let compute = hash.finish();
            // Keep explicit scheduling choices distinct as sweep cells.
            // These fields share the same encode computation.
            hash_override(&mut hash, 13, p.gather_dedup_phase3);
            hash_override(&mut hash, 14, p.tree_parallel_max_depth);
            hash_override(&mut hash, 15, p.tree_parallel_floor);
            hash_override(&mut hash, 16, p.tree_parallel_root_threshold);
            hash_override(&mut hash, 17, p.tree_parallel_small_image_fallback);
            (hash.finish(), compute)
        }
    }
}

// Field tags let absent overrides take no space. An all-None bundle leaves
// the base digest identical to the non-expert adapter.
fn hash_override<T: Hash>(hash: &mut Fingerprint, field: u8, value: Option<T>) {
    if let Some(value) = value {
        hash.write_u8(field);
        value.hash(hash);
    }
}

fn hash_lossy_overrides(hash: &mut Fingerprint, p: &LossyInternalParams) {
    hash_override(hash, 1, p.try_dct16);
    hash_override(hash, 2, p.try_dct32);
    hash_override(hash, 3, p.try_dct64);
    hash_override(hash, 4, p.try_dct4x8_afv);
    hash_override(hash, 5, p.fine_grained_step);
    hash_override(hash, 6, p.k_info_loss_mul_base.map(float_bits));
    hash_override(
        hash,
        7,
        p.entropy_mul_table.as_ref().map(|t| {
            [
                t.dct8, t.dct4x4, t.dct4x8, t.identity, t.dct2x2, t.afv, t.dct16x8, t.dct16x16,
                t.dct16x32, t.dct32x32, t.dct64x32, t.dct64x64,
            ]
            .map(float_bits)
        }),
    );
    hash_override(hash, 8, p.cfl_two_pass);
    hash_override(hash, 9, p.cfl_keep_best);
    hash_override(hash, 10, p.chromacity_adjustment);
    hash_override(hash, 11, p.patch_ref_tree_learning);
    hash_override(hash, 12, p.non_aligned_eval);
    hash_override(hash, 13, p.enhanced_clustering_vardct);
    hash_override(
        hash,
        14,
        p.ans_histogram_strategy_vardct
            .map(|strategy| strategy as u8),
    );
    hash_override(hash, 15, p.k_ac_quant.map(float_bits));
    hash_override(hash, 16, p.lossy_search_seeds);
}

fn hash_lossless_overrides(hash: &mut Fingerprint, p: &LosslessInternalParams) {
    hash_override(hash, 1, p.nb_rcts_to_try);
    hash_override(hash, 2, p.forced_rct.map(|rct| rct.0));
    hash_override(hash, 3, p.wp_num_param_sets);
    hash_override(hash, 4, p.forced_wp_mode);
    hash_override(hash, 5, p.tree_max_buckets);
    hash_override(hash, 6, p.tree_num_properties);
    hash_override(hash, 7, p.tree_threshold_base.map(float_bits));
    hash_override(hash, 8, p.tree_sample_fraction.map(float_bits));
    hash_override(hash, 9, p.tree_max_samples_fixed);
    hash_override(hash, 10, p.use_streaming_dedup);
    hash_override(hash, 11, p.gather_dedup);
    hash_override(hash, 12, p.tree_learn_seeds);
    hash_override(hash, 18, p.lloyd_max_buckets);
}
