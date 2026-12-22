# Changelog

[![Commits since latest release](https://img.shields.io/github/commits-since/imazen/zenjxl/latest?style=flat-square)](https://github.com/imazen/zenjxl/releases)

## [Unreleased]

### QUEUED BREAKING CHANGES
- None yet.

## [0.3.0] - 2026-12-22

Major ecosystem upgrade adopting `zenpixels 0.6`, `zencodec 0.2`, unconditional
`#![forbid(unsafe_code)]`, multicore encoding and decoding by default, and thin
facade delegation onto `zenjxl-decoder 0.4.1` and `jxl-encoder 0.4.1`.

### Highlights
- **Thin facade over native codecs (#52, #54–#75, #78):** Moves job admission,
  resource estimates, container box framing, metadata rewrite, operating-point
  evidence, JPEG quality-target search, and `zencodec` still/row/animation jobs
  into `zenjxl-decoder 0.4.1` and `jxl-encoder 0.4.1` while keeping `zenjxl`
  as a unified, minimal facade (`docs/DESIGN.md`).
- **Multicore enabled by default (#53):** Default features now include
  `parallel` (encoder) and `threads` (decoder) alongside `encode`, `decode`,
  and `cms` (pure-Rust `lcms` color management). Use `.with_threads(1)` /
  `decode_with_parallel(..., Some(false))` / `ThreadingPolicy::Sequential` for
  single-threaded execution, or disable default features and enable
  `encode,decode,cms`.
- **Native sans-I/O streaming & O(1)-canvas animation (#46, #48):**
  `JxlIncrementalDecoder` streams packets natively via `zenjxl-decoder` with
  batched parallel multi-group decoding (`StreamingMode::ParallelBatches`) and
  progressive LF/AC previews. `JxlAnimationFrameDecoder` performs a zero-pixel
  header admission scan up front and decodes one composited frame at a time in
  O(1)-canvas memory; `JxlAnimationFrameEncoder` supports exact rational clocks
  and F32 HDR transfer layouts.
- **Cooperative cancellation & `how-far` progress (#48):** Unified borrowed and
  retained `how-far` `Pulse` / `enough::Stop` polling across decode, encode,
  incremental streaming, and animation with real `(group, pass)` work units.
- **Checked image collections, inventory & metadata rewrite (`collections`,
  `inventory`, `metadata-rewrite`):** Multi-frame/layer collection decoding with
  native inverted CMYK and bit-exact spot-color rendering verification (#75),
  container byte inventory without pixel decode, and lossless Exif/XMP/gain-map
  rewrite planning.

### Breaking changes
- **`zenpixels 0.6` pixel types:** `PixelBuffer`, `PixelSlice`, and
  `PixelDescriptor` are replaced by `PixelBuf`, `PixelView`, and `PixelFormat`;
  whole-image and animation decode adopt native-aligned storage directly with
  explicit active color profiles.
- **`zencodec 0.2` error envelope:** `zencodec` trait implementations now use
  `At<zencodec::CodecError>` as their associated `Error` type (preserving
  `JxlError` causes inside the envelope).
- **`JxlError::LimitExceeded` carries `LimitKind`:** Changed from
  `LimitExceeded(String)` to `LimitExceeded(String, zencodec::LimitKind)` to
  report the exact resource cap exceeded (`Width`, `Height`, `Pixels`,
  `Memory`, `InputSize`, `OutputSize`, `Frames`).
- **`JxlAnimationFrameDecoder` is `!Sync` (still `Send`):** Holds a persistent
  native streaming decoder instead of eagerly buffering all frames.
- **Unconditional `#![forbid(unsafe_code)]`:** Underlying `zenjxl-decoder 0.4.1`
  removed `allow-unsafe` and raw-pointer output buffers.
- **Expert sweep identifier rename:** `prog2` keeps precision-split mode, now
  named `Quantized3Pass` instead of `DcVlfLfAc`; opt-in `butteraugli-loop`
  upgrades to `butteraugli 0.10`.
- **MSRV raised to Rust 1.93** (edition 2024).

### Added
- Native `EncodeAdmission`, `ResolvedEncodeJob`, and `SizeTargetOutcome`
  re-exports under `encode` (#78).
- Native `native_decoder` and `native_encoder` re-exports under `zencodec`
  (#78).
- `reconstruct-hdr` feature reconstructing HDR linear `f32`/`f16` output from
  SDR-base `jhgm` gain maps (ISO 21496-1) in stored coordinates before base
  orientation (#78).
- `jpeg-lossy` closed-loop JPEG→JXL recompression (`Coarsen`, `Reencode`,
  `Auto`) delegated to `jxl-encoder` (#78).
- Display P3 and BT.2020/BT.2100 native encode descriptors and leading/trailing
  container EXIF/XMP in `probe()` (#47).

### Fixed
- **Decode resource estimate reference-frame bound (#76):** Account for up to
  four retained `f32` reference frames (`+64 B/px`) in `peak_memory_bytes_max`
  and saturate cleanly on extreme dimensions (now delegated to
  `zenjxl-decoder 0.4.1`).
- **Native CMYK & spot rendering in collections (#75, #78):** Composited
  collections preserve inverted CMYK layout when Black is retained, keeping
  black and alpha available as separate planes; verified against `libjxl` across
  132 RGB/grayscale/CMYK spot samples.
- **Level 10 still memory reservation & trailing metadata (#45, #53, #78):**
  Reserve Level 10 still output against the memory budget, align probe ICC cap
  with structural inventory (`16 MiB`), and preserve trailing Exif/XMP/gain-map
  boxes during Level 10 probing.
- **Color & Exif box ordering on encode:** Use Relative rendering intent by
  default for CICP headers, preserve PQ/HLG/wide-gamut descriptors when metadata
  is omitted, and place animation Exif/XMP in libjxl box order.

### Dependencies
- Paired with `zenjxl-decoder 0.4.1`, `jxl-encoder 0.4.1`, `zenpixels 0.6`,
  `zenpixels-convert 0.6.2`, `zencodec 0.2`, `zenmeta 0.1`, `lcms 0.1.2`,
  `enough 0.4.5`, and `whereat 0.1.5`.

## [0.2.1] - 2026-05-02

### Changed
- Bump minimum `jxl-encoder` dependency to 0.3.1 (published with the
  `__expert` cargo feature + segmented `LossyInternalParams` /
  `LosslessInternalParams`). Drops the local `[patch.crates-io]`
  override.

### Added
- `validate()` methods on zenjxl-owned Config types (`JxlEncoderConfig`,
  `JxlDecoderConfig`) and a new `ValidationError` enum re-exported from
  the crate root. Setters keep clamping out-of-range inputs as before;
  `validate()` is an opt-in fail-fast for batch jobs that want to
  refuse silently-clamped values. Catches `generic_quality` outside
  `0.0..=100.0` (or NaN) — the only zenjxl-side knob whose setter does
  not clamp. A `JxlEncoder` variant on `ValidationError` is reserved
  behind `__expert` for forwarding `jxl-encoder::ValidationError` once
  upstream lands its own `validate()` methods. New `tests/validate.rs`
  covers happy-path, out-of-range, NaN, and clamped-setter cases.
- New `__expert` cargo feature forwards `jxl-encoder/__expert` for
  picker training and codec calibration sweeps. Re-exports the
  segmented `LossyInternalParams` and `LosslessInternalParams` types
  plus `EncoderMode` and `EntropyMulTable` at the crate root (gated
  behind `__expert`); the
  `LossyConfig::with_internal_params(LossyInternalParams)` /
  `LosslessConfig::with_internal_params(LosslessInternalParams)`
  builders on the already-re-exported `LossyConfig` / `LosslessConfig`
  do the work. Double-underscore prefix signals "private — do not
  depend on this in production code." Anything in the underlying
  escape hatch may change without semver bumps. Pulls jxl-encoder's
  `__expert` feature; see jxl-encoder feat/expert-internal-params
  branch.
- `tests/expert_forwarding.rs` smoke test (gated on `__expert`)
  verifying that `LossyInternalParams` (`try_dct16` /
  `try_dct32 = Some(false)`) and `LosslessInternalParams`
  (`nb_rcts_to_try = Some(0)`) overrides propagate through the
  re-exports and change the produced JXL bitstream. Exhaustive
  per-knob coverage lives upstream in jxl-encoder's
  `effort_expert_tests`.

### Changed
- Tracks jxl-encoder's segmentation refactor
  (imazen/jxl-encoder#26): the previously re-exported `EffortProfile`
  is now `#[doc(hidden)]` upstream and the
  `with_effort_profile_override` builders are removed. zenjxl now
  re-exports the per-mode `LossyInternalParams` /
  `LosslessInternalParams` (`#[non_exhaustive]`, `Default`, all fields
  `Option<T>`) and forwards them via the new `with_internal_params`
  builders. The escape hatch is still gated behind `__expert`; the
  surface area is just narrower per mode (lossy knobs cannot be handed
  to the lossless encoder and vice versa).

### Internal
- While jxl-encoder's `feat/expert-internal-params` branch is
  unmerged, `[patch.crates-io] jxl-encoder` points at the sibling
  worktree `../jxl-encoder--expert/jxl-encoder`. Revert to
  `../jxl-encoder/jxl-encoder` once the branch lands, and drop the
  patch entirely once the rename publishes. Both must happen before
  any zenjxl release.

## [0.2.0] - 2026-04-17

### BREAKING CHANGES
- Re-exports from `jxl-encoder` which bumped 0.2 to 0.3

### Added
- `parallel` feature forwards to `jxl-encoder/parallel`, enabling rayon-based
  per-frame parallelism inside the encoder (7229b95). Previously, callers
  could only parallelize across encode calls — now a single high-effort
  encode can saturate multiple cores. Thanks to the `jxl-encoder` crate for
  providing the underlying parallelism.
- Accept `RGBX8_SRGB` and `BGRX8_SRGB` descriptors in `supported_descriptors()`
  and encode dispatch, stripping the undefined padding byte and routing as
  `PixelLayout::Rgb8` (ff0cf3e). Applied across `Encoder::encode`, `push_rows`,
  and `AnimationFrameEncoder::push_frame`; round-trips verified against the
  `zenjxl-decoder` path.
- Surface JXL `ToneMapping.intensity_target` as zencodec
  `ContentLightLevel.max_content_light_level` for HDR-aware downstream code
  (4151b03, #3). Only reports values above the 255-nit SDR default; leaves
  MaxFALL at 0 since JXL has no equivalent signal.
- Set `ColorAuthority::Cicp` when JXL carries enum (CICP) color encoding with
  `want_icc=false`, so CMS code trusts the structured signaling over the
  synthesized ICC copy (5e85028, #2).

### Changed
- Migrate `ThreadingPolicy` plumbing to the `is_parallel()` helper from
  `zencodec` 0.1.18 (d50c81d). Uses `Sequential`/`Parallel` in place of the
  deprecated `SingleThread`/`Unlimited` variants.
- Bump `zencodec` to 0.1.13, picking up JP2/DNG/RAW/SVG format detection and
  the `max_total_pixels` resource limit (93dcfe6).

### Fixed
- Update `policy_to_threads` doc comment to match `jxl-encoder`'s ambient
  rayon pool semantics: `threads=0` means "use the ambient pool" rather than
  "create a default pool" (9ab0cab). Simplified the `Balanced`/`Unlimited`
  match arms accordingly.

### Documentation
- README: add the `parallel` feature row to the feature table, drop the
  stale `zennode`/`EncodeJxl`/`DecodeJxl` references, and switch shields.io
  badges to `?style=flat-square` for repo-wide consistency (03fdacd).

### Internal
- Gitignore tooling noise (`.superwork/`, `.claude/`, `.zenbench/`,
  `copter-report/`, profraw/profdata, fuzz logs, `Cargo.toml` backups) and
  exclude dev-only files (`CLAUDE.md`, `CONTEXT-HANDOFF.md`, `.github/`,
  `justfile`, `fuzz/`) from the published crate package (cbfcdb7).
- `cargo fmt` pass (2245d3e).

## 0.1.1 (2026-04-01)

- Bump `jxl-encoder` 0.1.4 -> 0.2.0, `zenjxl-decoder` 0.3.4 -> 0.3.5
- Bump `zencodec` 0.1.11 -> 0.1.12 (fixes `parse_iso21496_fmt` API change)
- Re-enable 13 tests previously blocked by zenjxl-decoder 0.3.4 panic

## 0.1.0 (2026-04-01)

Initial release.

- JPEG XL encoding via `jxl-encoder` 0.2.0 with effort/quality/distance controls
- JPEG XL decoding via `zenjxl-decoder` 0.3.5 with streaming support
- `zencodec` trait integration (feature-gated)
- Gain map (HDR) support with ISO 21496-1 metadata parsing
- Probe API for extracting JXL image info without full decode
- Butteraugli-loop encoding (feature-gated)
- Multi-threaded decoding (feature-gated)
