# zenjxl

Thin Rust wrapper around `jxl-encoder` (pure-Rust JPEG XL encoder) and `zenjxl-decoder` (pure-Rust decoder, lib name `jxl`). Most knob selection delegates to jxl-encoder internals via the `__expert` feature; this crate exposes a Rust-friendly API surface on top.

## Known Bugs

- Pixel 0.6 integration: the frozen jxl-encoder `3bb03416` still uses pixel/converter 0.5 and passes that metadata into the root's pixel 0.6 zenmeta serializer (`hdr/from_sdr.rs:516`). The `jpeg-lossy` → `jpeg-reencoding` → `hdr-gainmap` feature chain makes all-feature compilation require a compatible reviewed encoder revision. The default zencodec encode adapter also exposes the old encoder Orientation identity at `src/codec.rs:918`; decode/collection checks remain independently usable. Do not bridge via floats or remove features. The wrapper gain-map carrier now uses the borrowed ImageView API with explicit stored-coordinate identity on both views.

- The integration graph pins the paired pixel, codec, HDR and JPEG sources.
  External roots need the same patches until publication. Use
  `just contract-identity` to check the resolved shared types.
- The decode row-sink fallback reports identity in `orientation_applied`
  even after a still-image orientation bake. The animation adapter currently
  applies codestream orientation regardless of its job's orientation hint.
- Alternate-gamut `jhgm` bundles need their alternate color declaration
  resolved before gain application. The legacy HDR adapter computes in
  the base gamut.

## Variant generation / sweep infrastructure (added 2026-06-11)

The zenjpeg variant-generation patterns are adopted here — **read
`docs/VARIANT_GENERATION.md` first** (jxl-specific adoption + the
dominance/trial/metric audit); the codec-neutral playbook (16 patterns)
lives in `zenjpeg/docs/VARIANT_GENERATION.md`.

- `src/sweep.rs` (gated `encode` + `__expert`): mode-discriminated
  `LossyVariant`/`LosslessVariant`, `SweepAxes × QualityGrid` planner with
  budget ladder, FNV byte-identity `fingerprint` over resolved state
  (generic-q calibration plateau q≤20 dedupes), curated axes with
  provenance table in the module docs. Class-conditional alpha axes
  (`AlphaCoding`, `keep_invisible`, lossless `zero_invisible`) live in the
  separate `SweepAxes::modes_full_alpha` preset — sweep them on RGBA input
  only; `tests/alpha_axes_class_conditional.rs` is the two-sided gate.
- `JxlEncoderConfig::resolve_plan()` (`zencodec`+`encode`+`__expert`):
  reads the same stored upstream config the encode consumes; lossless
  plans report dead knobs. `validate()` rejects noise×lossless.
- `examples/sweep_validate.rs` — the empirical harness (inert steps,
  fingerprint contracts, **lossless roundtrip exactness**, ordering, ssim2
  floors). Run via `just sweep-validate`; needs
  `CODEC_CORPUS_DIR=$HOME/work/codec-eval/codec-corpus`. Re-run whenever
  axes, the fingerprint, or jxl-encoder bumps change — upstream
  `*InternalParams` are `#[non_exhaustive]`, so new knobs don't enter the
  fingerprint automatically. Results: `benchmarks/sweep_validate_jxl_*.tsv`
  (committed, git commit in header).
- The harness's maiden runs found jxl-encoder#68 (two independent e9+
  lossless bitstream-corruption causes, both fixed upstream 2026-06-10/11:
  `5eefe5f7` + `329f207d`) and #69 (lossless lz77/palette/patches knobs
  not consumed at the time; #69 closed 2026-06-11 — palette detection
  shipped and `palette_colors` is a real `LosslessAxes` axis since
  2026-07-02, while lz77/patches still stay out until wired). Follow-ups
  tracked in **imazen/zenjxl#8**.
- jxl-encoder's #68 fixes are **not yet in a crates.io release** — local
  builds get them via the `[patch.crates-io]` path dep; published-dep
  consumers (CI clones siblings, so it's covered) need the next
  jxl-encoder release (re-verified 2026-07-19: still true — crates.io
  0.3.1 tagged 2026-05-02; release ~11 weeks overdue). zenjxl-decoder
  0.3.9 is published (`^0.3.7` resolves to it).

## Canonical training data + indexes (added 2026-05-20)

**The canonical index for all ML data lives at `~/work/zen/DATA_PROVENANCE.md`.**

Quick paths:
- Trainer input: `s3://zentrain/canonical/2026-06-27/` (per `~/work/zen/DATA_PROVENANCE.md`; 2026-05-21 superseded)
- Master inventory: `~/work/zen/_ml-inventory-2026-05-20/00-MASTER-SYNTHESIS.md`
- Per-codec picker audit: `~/work/zen/_ml-inventory-2026-05-20/05-per-codec-pickers.md`

## ML/picker status (2026-05-20)

zenjxl ships **no internal picker.** Knob selection is delegated to `jxl-encoder` internals.

Training data for any future jxl picker lives in `benchmarks/zenjxl_*` (pareto sweeps + feature CSVs); the sweep planner above is the cell-generation side of that pipeline. For reference picker wiring see `~/work/zen/zenavif/src/auto_tune.rs` (the only production-shipped zen-codec picker).

## Fixed: shared row entry inherited refusal (2026-10-29)

The adapter advertised push_rows but inherited the default refusing begin. It
now retains and enforces the row declaration, including specialized one-shot
rejection and Pulse boundary reasons. Native algorithms and existing test
assertions are unchanged. Scope and receipts: `docs/declared-rows.md`.

## Fixed: whole-image integer-grid evidence (2026-11-06)

Native whole-image decode measures the delivered U8/U16 samples after rendering
and value conversion, then checks cancellation before returning. The adapter
retains that evidence through descriptor enrichment and byte-only orientation.
A coded eight-bit black/white fixture measures one bit; lossless RGB16/RGBA16
with off-grid samples measures sixteen. F32 output has no integer statement.
`just exact-depth-contract-check` runs the default encode/decode adapter suite,
strict all-target Clippy and no-default-features check.
`just exact-depth-check` also checks the decode-only feature set. These passed
against the root's frozen shared contract and native dependencies. Animation,
checked collections and reconstructed gain-map evidence are not qualified here.
