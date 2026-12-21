# Changelog

## [Unreleased]

- Composited collections now return native CMYK with an inverted CMYK layout when the decoder retains the black channel. Black and any alpha remain available as separate planes. Check `ColorContribution` before rendering retained spot colors.

- Enable multicore encoding (`parallel`) and decoding (`threads`) by default.
  Automatic lossless tree selection at efforts 1–7 can change file size with
  worker count. Disable defaults and select `encode,decode,cms` for the
  previous feature set.

- The `encode` feature re-exports the native `EncodeAdmission` and
  `ResolvedEncodeJob` types for still requests. Admission reports the
  selected workers and memory estimate used by the bound job. These
  types require the paired encoder development revision.

### QUEUED BREAKING CHANGES

- Use the paired jxl-encoder development revision for RGB8 lossless trials.
  It shares the pixel 0.6 orientation and gain-map metadata types with the
  zencodec and JPEG-lossy adapters. Registry jxl-encoder 0.4.0 lacks the trial
  helper. Development consumers need the encoder patch from this workspace
  until a compatible release is available.
- The expert sweep identifier `prog2` keeps the precision-split mode, now
  called `Quantized3Pass` instead of `DcVlfLfAc`. The encoder update also
  resolves Butteraugli 0.10 for the opt-in `butteraugli-loop` feature.
  Lossy output bytes can change when that feature is enabled.

- The zenpixels 0.6 cohort replaces `PixelBuffer`, `PixelSlice` and
  `PixelDescriptor` with `PixelBuf`, `PixelView` and `PixelFormat`.
  Whole-image and animation decode adopt native-aligned output storage
  directly. The output format describes the decoder's active color profile.
  Integer evidence reports a full-range grid common to the delivered channels.
- Reconstruct a `jhgm` gain map in stored coordinates before correcting the
  base orientation. The final byte permutation retains HDR metadata and
  color provenance.
- `JxlAnimationFrameDecoder` is now `!Sync` (remaining `Send`, matching
  `JxlIncrementalDecoder`) because it holds a persistent native streaming
  decoder instead of buffering all frames eagerly.
- The development graph pins the decoder source for native output-memory
  reservations and estimates. Published `zenjxl-decoder` 0.4.0 lacks those
  APIs. Separate development builds need the decoder patch from this workspace.

- Updated `zenjxl-decoder` to published `0.4.0` (removed `[patch.crates-io]` git pins across `Cargo.toml`, `fuzz/Cargo.toml`, and `validation/collections/Cargo.toml`): migrated `StreamSliceInput` to the
  `no_std`-native `JxlBitstreamInput` signature, switched incremental batching
  to `StreamingMode`, imported `JxlDecoderInner` from `api::low_level`, and
  unified per-step cancellation/progress onto `*_with_pulse` (`StopOnly::borrowed`).

### Native streaming decode, opt-in `how-far` progress, and default LCMS

- Replaced `WholeFileIncremental` with a native sans-I/O `JxlIncrementalDecoder`
  backed directly by `zenjxl-decoder`, sharing format negotiation,
  orientation, metadata, gain-map reconstruction, and resource admission across
  `decode`, `push_decoder`, and incremental delivery. Compatible layouts write
  directly into caller/sink storage without a redundant whole-output copy;
  container F32 HDR/gain-map decodes defer final sample clamping until trailing
  `hCdR`/`jhgm` boxes resolve. Pull-based `StreamingDecode` remains unsupported
  (advertises `false`, returns typed `RowLevelDecode`).
- Enabled opt-in batched parallel streaming (`parallel_streaming_batches`) when
  the sink declines intermediate previews for eligible multi-group single-pass
  frames once their dependencies arrive, eliminating 1-thread incremental
  backpressure on multithreaded streams while preserving bit-exact progressive
  LF/AC preview passes for opted-in sinks.
- Wired borrowed per-step `&dyn Pulse` and retained `SharedPulse` directly into
  native header, frame, and trailing-box checkpoints (`Cancelled` vs `TimedOut`
  preserved through `whereat::At<JxlError>`), removing the `NotShareable`
  refusal on synchronous decode and animation paths.
- Added opt-in `how-far` progress reporting across `decode`, `push_decoder`,
  `JxlIncrementalDecoder`, and `JxlAnimationFrameDecoder` backed by real
  completed HF `(group, pass)` work units (no byte-only advances; progress
  reporting is bypassed when `may_report()` is `false`, and caller phase
  ownership is preserved).
- Enabled pure-Rust `lcms` color management by default (`cms` feature, pluggable
  via `JxlDecoderConfig::with_cms` / `without_cms`) with 0-byte RGBA8 parity
  against `djxl` v0.12 on Level-10 CMYK streams.
- Advanced `jxl-encoder` to `7b806f0d`, aligned `zenjxl-decoder` pins across
  `Cargo.toml`, `validation/collections/Cargo.toml`, and `fuzz/Cargo.toml` to
  public `imazen/zenjxl-decoder` (`e2cb1948`), and synced all five shared
  contract pins in `fuzz/Cargo.toml`.
- Advanced the public `imazen/zenjxl-decoder` pin across `Cargo.toml`,
  `validation/collections/Cargo.toml`, and `fuzz/Cargo.toml` to `5d9c78a4`
  (unconditional `#![forbid(unsafe_code)]`, with the `allow-unsafe` feature
  removed).
- Replaced eager whole-animation `VecDeque<OwnedAnimationFrame>` buffering in
  `JxlAnimationFrameDecoder` with two-stage O(1)-canvas streaming: a zero-pixel
  header-only admission scan (`scan_frames_only`) on first render enforces
  `max_frame_headers`, `max_frames`, `max_total_pixels`, `max_animation_ms`,
  single-canvas `max_memory`, truncation checks, and trailing EXIF/XMP metadata
  up front, followed by one-frame-per-call composited streaming decode with
  borrowed per-call `Pulse` cancellation, `loop_count()` at open, and
  frame-level `how-far` progress.
- Unified `JxlAnimationFrameEncoder` onto `JxlEncoder` and `jxl-encoder`'s
  native `EncodeRequest::encode_animation`: supports exact rational clocks
  (`tps_numerator` `1..=2^30`, `tps_denominator` `1..=1024`), full color/ICC/
  HDR (`hCdR`/intensity target)/EXIF/XMP metadata forwarding, F32 PQ/HLG/BT.709
  transfer layouts, atomic cumulative admission (`max_frames`,
  `max_total_pixels`, `max_animation_ms`, `max_memory`, `max_output_bytes`, and
  remaining-budget subtraction), and combined retained/borrowed `Pulse`
  cancellation reaching inside native animation encoding.
- Aligned probe ICC cap with structural inventory (`16 MiB`, preserving the
  `64 MiB` parsing budget) and added header-only trailing box scanning for
  one-shot animation decodes so trailing `Exif`, `xml `, `jhgm`, and `hCdR`
  metadata match `AnimationFrameDecoder` and structural inventory while
  preserving the first frame when later frames are incomplete.
- **Debloat & modularity:** removed unused `linear-srgb` from `[dependencies]`,
  gated `imgref` behind `jpeg-lossy` and `__expert` (and `[dev-dependencies]`),
  gated `zencodec`-only decode helpers cleanly, and split oversized `codec.rs`,
  `sweep.rs`, and `decode.rs` into focused submodules (`< 2,000` lines per file).

### Earlier changes

- Upgrade `archmage` dev-dependency to `0.9.33`, advance `[patch.crates-io]`
  pins for `jxl-encoder` (`c087fbd6`), `ultrahdr-core` (`c67bee41`), `zenflate`
  (`7270e38f`), and `butteraugli` (`48387382`) while keeping `zenjxl-decoder`
  at `e1c366b0`, and propagate errors from `jxl_encoder::append_gain_map_box`.

- Bump dependency version floors (`enough` 0.4.5, `almost-enough` 0.4.5,
  `linear-srgb` 0.6.12, `imgref` 1.12.3, `thiserror` 2.0.21, `zenutils-apidoc`
  0.1.1), advance `zenflate` (`f6c96cc`) and `butteraugli` (`e45310c`) patches,
  align `fuzz/Cargo.toml` contract/decoder pins with root (`zencodec` `3f4fd14f`,
  `zenpixels` `18afc75f`, `zenjxl-decoder` `e1c366b0`), and refresh public API
  snapshots.

- Whole-image integer decode measures the current `ExactDepth` after rendering;
  byte-only orientation retains the evidence. Coded bit depth remains separate,
  and floating output carries no integer-grid statement.

- Fresh zeroed output buffers use allocator-zeroed storage while retaining fallible errors and infallible overflow/allocator handling.

- Shared row encoding now admits and retains canvas declarations, validates strips/completion, rejects one-shot paths after admission, and preserves Pulse reasons at row boundaries. Output remains AT_FINISH; see `docs/declared-rows.md`.

- Align native metadata rewriting and testkit with the shared 0.2 contract via
  version edges, allowing consumer root patches to select one core family.

- Enable native JPEG metadata detection explicitly for JPEG-lossy recompression.
- Pin standalone native dependencies and the independent collection graph to
  the paired Pulse/pixel contract; retain the collection-capable decoder.

### zencodec Pulse controls

- Adopt zencodec's Pulse controls at review revision `f73a7e0e` (the
  `.zencodec` checkout, zenmeta and the testkit). Encode and decode jobs keep
  the `SharedPulse` from `with_pulse`; the animation traits take
  `Option<&dyn zencodec::Pulse>`. Checked collections retain the opened
  operation's latched `SharedPulse` from `CollectionOpenContext::pulse` for
  every selection; native decoders poll an owned view of that same pulse.
  Metadata rewriting names `RewriteRequest`. No stage reports progress yet.

### Checked image collections

- Declare reconstructed auxiliary samples on the emitted color sample grid.
  Keep source reduction factors separate; the shared output contract checks
  dimensions and freezes registration through mapping and color replacement.

- Retain native auxiliary allocations independently when shared image output
  replaces packed color. The old color charge releases after original clones
  drop; auxiliary samples, addresses, interpretation and charges stay intact.

- Honor shared `OpenRequest::with_output_storage(StorageBudget)`. Color and
  auxiliary payloads are admitted before native writes; the shared owner keeps
  charges through publication and the last image clone. Refusal is recoverable
  after held outputs drop, without an unaccounted fallback. Native workspace,
  input, metadata and owner allocations remain outside this payload budget.
  Both allocation modes use word-aligned backing storage for F32 mappings.
  Each request supplies its own pool through one immutable registry; cloned
  requests share admission without retaining codec-specific storage settings.
- Enforce `max_input_bytes` on the actual immutable resident slice before
  parsing either view. Retain typed/traced `InputSize` refusal and exclude this
  handled field from mixed unsupported-configuration reports. Native workspace
  and the other shared decode caps remain unqualified.
- Root integration builds use one pinned checkout for registry and Git shared
  contract edges; CI rejects duplicate contract identities. This keeps existing
  HDR reconstruction compatible with the collection feature. Pixel ownership
  examples retain layout/context; the JPEG scoring helper explicitly removes
  stride padding and alignment prefixes when extracting packed RGB8 bytes.
- Add optional `collections` support through `collection::JxlCollectionConfig`
  and the shared `CodecSet`. The composition view is fixed at open: rendered
  presentations or raw layers with signed placement, blend/reference facts,
  auxiliary channels, native timing and explicit reversed CMYK polarity.
- Preserve actual F32 sample/color ownership through publication policy.
  Resident input is required; child discovery, regions and unqualified shared
  resource/policy requirements return typed refusals. Native discovery and
  replay have separate image-count and frame-header allowances. This is not a
  global memory-admission or progressive-input implementation.
- Add an isolated consumer graph with pinned contracts and native decoder.
  Decode-only compilation no longer includes unused encode validation helpers.
  See [the collection contract](docs/COLLECTIONS.md).

### Dependency integration

- Reconstruct HDR with ultrahdr-core 0.6, enabling its explicit f16 output feature. The six gain-map rendering tests pass against the pinned current-main implementation.

- Use zencodec/zenmeta/testkit `d327434b` in the library and standalone fuzz graph, matching streaming consumers. Shared policy/inventory tests in both feature states, metadata rewrite tests and inventory fuzz compilation pass (`just contract-pin-check`).

### Added

- Incremental (sans-I/O) decode: `dyn_incremental_decoder` returns
  `zencodec::helpers::WholeFileIncremental` and `DecodeCapabilities::incremental`
  is declared, so the zencodec-io drivers (files, streams, async sources) serve
  JPEG XL. The header is reported as soon as it probes; rows come from
  `push_decoder` once the whole file is offered. The decoder core already reads
  through a resumable bitstream input, so a native path that decodes as bytes
  arrive is a follow-up.

### Fixed (colour and Exif on encode)

- CICP-to-JXL color encoding uses Relative rendering intent, the spec default, including Display P3 and PQ. This changes the header policy only; it adds no metadata plumbing or public API (`bbfc7a0b`).

- Animation Exif and XMP go in libjxl's box order: between the codestream header (the first `jxlp` box) and the frames, with no box after them; a 16-bit lossless animation's level-10 container is no longer nested inside a `jxlc` box. The adapter calls `jxl_encoder::wrap_in_container` instead of a local copy. Test: `animation_exif_xmp_roundtrip` (`c4715a1a`).
- PQ, HLG and wide-gamut pixels encoded with no colour metadata were tagged sRGB: the encoder read only `Metadata`. It now falls back to the pixel descriptor's colour when the metadata describes none and the descriptor says something the JXL default doesn't. Test: `hdr_and_wide_gamut_descriptors_are_signalled_without_metadata`.
- An EXIF blob in JPEG APP1 form (`Exif\0\0` + TIFF) went into the Exif box verbatim. The prefix is now stripped on the still and animation paths. Test: `a_jpeg_exif_prefix_is_not_boxed`.

### Dependency integration

- Align temporary zencodec/zenmeta/testkit pins with the checked fidelity and operation-matrix contracts (`4fda4391`). Replace coordinated git pins with released versions before publication.


### Tests

- Run reusable testkit checks for rational timing, policy admission, inventory
  limits/dispatch and rewrite payload preservation, with inventory on and off.


- Keep the independent fuzz workspace on the same shared-contract revision as
  its codec dependency, avoiding duplicate zencodec trait identities.

### Shared rewrite contract

- Migrate unpublished metadata rewrite errors to typed `LimitKind` values.
  Pin zencodec/zenmeta to `47895ac4`; retain configured resource-limit rejection.

### Animation timing

- Implement ordinary rational timing with cumulative millisecond rounding and
  return the duration actually encoded. Explicit exact timing selects a common
  clock and rescales buffered durations with checked arithmetic. Zero-tick
  display frames are rejected because JXL uses them as reference frames.
- Preserve native rational durations when decoding, including 30000/1001 clocks.
- Failed memory admission no longer charges a rejected frame to later frames.
- Pin the coordinated, unpublished zencodec/zenmeta contract from PR138. Existing
  published millisecond entrypoints retain their signatures.
- CI targets macOS ARM64 only.

### Metadata integration

- Add default-off `metadata-rewrite` and `metadata::rewrite`, relocating the
  JXL planner from zencodecs (`aa21cba0`). Public types belong to zencodec;
  zenmeta supplies bounded packet processing and plan assembly. This additive
  API needs neither encoder/decoder features nor zenpipe. The contract pin is
  now `a31a9b68`; published 0.2.1 has no metadata rewrite API.

- Integration source: `354e35e0`. Registry 0.2.1 comparison finds only the
  existing LimitExceeded tuple-field break; manual review retains the eight
  existing associated-error changes below. See docs/INVENTORY.md for evidence.

- Add default-off `inventory`, reusing PR24 (`3fa2837f`) and its original
  regression fixtures. Disabled jobs return typed unsupported; part-cap failures
  retain InventoryParts rather than being labeled as memory limits.
- Preserve cancellation through nested gain-map header scans, including
  one-shot timeouts on empty and malformed input.
- Carry PR24's trailing-container poll repair (`12ee9f52`): still-image decode
  now consistently reads trailing Exif/XMP/jhgm. Later copies can replace earlier
  metadata and a surfaced gain map can affect HDR reconstruction or its error.
  Animation and codestream-slack limitations remain documented in INVENTORY.md.
- Pin unpublished zencodec (`c1c3292f`) and the lean decoder scan (`f27c5c6f`)
  for integration. These must become released dependencies before publishing.


### QUEUED BREAKING CHANGES
- Review-only `JxlCollectionConfig::with_output_storage`, introduced in
  `a266a58d`, moves to shared `OpenRequest::with_output_storage`. The native
  factory implements `open_with(CollectionOpenContext)`; its configuration
  is `Copy` again and contains only codec-specific discovery limits.
- zencodec trait impls' associated `Error` type changed from `At<JxlError>`
  to `At<zencodec::CodecError>` (the envelope, Pattern B) — breaking for code
  that names the trait impls' associated `Error` type. See *Changed* below
  for the full description (merged as `30778c4`, PR #16). The package
  version was already bumped 0.2.1 → 0.3.0 in-tree ahead of release.
- `JxlError::LimitExceeded` gained a second field: was `LimitExceeded(String)`,
  now `LimitExceeded(String, zencodec::LimitKind)` — breaking for code that
  pattern-matches the old 1-tuple shape. Carries the real cap that was hit
  (`Width`/`Height`/`Pixels`/`Memory`/`InputSize`/`OutputSize`/`Frames`)
  instead of a single hardcoded `LimitKind::Memory` value. See *Fixed* below.
- Two additive `JxlError` variants (`MalformedImage`, `InvalidState`) were
  added alongside the taxonomy reshape — additive on the already
  `#[non_exhaustive]` enum, but batched here since they land in the same
  0.3.0 release as the other breaks. See *Fixed* below.

**Release gate cleared:** zenjxl 0.3.0's `CategorizedError` taxonomy adoption
(zencodec#103, reshaped into a two-level origin-first taxonomy —
`Image`/`Request`/`Resource`/`Policy`/`Stopped`/`Io`/`Internal` — by #116, and
including the `Lifecycle` -> `Stopped` rename) now resolves directly against
the published zencodec 0.1.26: the declared `zencodec` requirement is bumped
to `"0.1.26"` and the `[patch.crates-io]` git pin no longer floats on an
unmerged branch/rev. The patch entry itself stays, repointed at the
content-identical `v0.1.26` release tag, because `zencodec-testkit` (the
dev-only conformance-harness dependency providing
`check_decode_truncation_series`) is still unpublished and path-deps
`zencodec` internally — without the patch, the graph would resolve two
distinct `zencodec` crates (crates.io 0.1.26 + the testkit's git checkout)
and fail with "multiple different versions of crate zencodec". Both the
patch and the `zencodec-testkit` dev-dep are tag-pinned (not a bare rev) to
`v0.1.26` so they can't drift apart. `ErrorCategory` was never published
prior to 0.1.26, so adopting the reshape was not a break of released API.

### Notes (unreleased)
- **2026-09-05 — jxl-encoder 0.4.0 pin re-verified clean; the "still broken"
  reports were a stale-checkout artifact, not a regression.** Two independent
  zensim-side sessions today (re)reported `zensim-bench` failing to resolve
  because `zenjxl` pins `jxl-encoder = "^0.3.2"` — the exact symptom `2f72774`
  fixed six days ago. Root cause: this repo's local working copy (the one
  `zensim-bench`'s `[patch.crates-io]` path entry reads off disk) had not been
  fetched past `ecda4c9` (2026-08-28), eight commits behind `2f72774`, so the
  fix existed on `main@origin` but was invisible to any sibling checkout that
  hadn't advanced. `jj git fetch && jj new main@origin` picks it up; no zenjxl
  code changed. Re-ran the full `just ci` matrix (fmt-check, all 5 clippy
  feature variants, all 9 feature-check build/test variants including
  `--all-features`) after the fetch — 0 failures, 0 warnings, rc=0 in 1189s.
  Lesson for anyone hitting this again: a stale path-dependency checkout is
  indistinguishable from a live defect until you fetch it.
- **2026-08-29 — third-party dependency pass: nothing to change here, and that
  is the finding.** Recorded because a "no diff" result is indistinguishable
  from "never audited" when someone sweeps the workspace later — a coverage
  audit did in fact flag this crate as having had no dependency pass.
  (The predecessor commit `e5d68eb` carries this message but landed **empty**;
  this commit is the content it should have had.)
  - **The lockfile step is a structural no-op.** `Cargo.lock` is gitignored
    here, so there is no committed lock to refresh — CI resolves fresh on every
    run and is therefore *already* continuously on the newest versions the
    manifests allow. Locally, 20 third-party packages moved under the existing
    requirements (`thiserror` 2.0.19 → 2.0.20, `imgref` 1.12.2 → 1.12.3,
    `zerocopy` 0.8.55 → 0.8.56, `wide` 1.6.0 → 1.7.0, `flate2` 1.1.9 → 1.1.10
    plus `zlib-rs` 0.6.7, `safe_arch` 1.1.0 → 1.2.0, `wasm-bindgen` 0.2.126 →
    0.2.127, `zune-core` 0.5.1 → 0.5.3, and the `bytemuck_derive` / `crc32fast` /
    `either` / `log` / `num-integer` / `syn` set). The `zenanalyze` git rev was
    deliberately held — a third-party pass does not move the zen-family graph.
  - **No third-party requirement is blocking anything.** The only dependency
    behind its latest release is `ultrahdr-core` 0.5.0 → 0.6.0, which is
    zen-family and therefore out of scope here.
  - **Verified at those versions** on aarch64-apple-darwin: `cargo test`
    (default features) green; `cargo test --all-features` **155 passed /
    0 failed**, including all four `parallel_determinism` byte-identity gates —
    `lossy_e7`, `lossy_e9`, `lossless_e9_default` and
    `lossless_explicit_sectioned_modes` (3 sectioned modes × efforts 5/7/9 ×
    thread counts 1/2/4/ambient; 18.5 min in a debug build);
    `clippy --all-features --all-targets -D warnings` clean; `cargo fmt --all
    --check` clean.
  - `[patch.crates-io]` redirects `jxl-encoder`, `zenjxl-decoder` and `zenjpeg`
    to the sibling checkouts, so those gates exercised the **local** sibling
    sources rather than the registry releases — which is also what CI does, as
    it clones the patched siblings.

### Changed (unreleased)
- **`zencodec` / `zenpixels` / `zenpixels-convert` requirements now span the
  published minor and the next one**: `zencodec >=0.1.26, <0.3.0`, `zenpixels
  >=0.2.11, <0.4.0`, `zenpixels-convert >=0.2.13, <0.4.0`. For a `0.x` crate
  Cargo treats the minor as the major, so the plain `"0.1.26"` meant `^0.1.26` =
  `>=0.1.26, <0.2.0` and a `zencodec 0.2.0` release would have been invisible
  until this manifest was hand-edited. Floors are unchanged and nothing newer is
  published, so resolution is identical (`cargo metadata --all-features`: one
  `zencodec 0.1.26`, one `zenpixels`, one `zenpixels-convert`). The two
  `imazen/zencodec` **git** entries (the `[patch.crates-io]` tag pin and the
  `zencodec-testkit` dev-dep) are deliberately untouched — a patch replaces the
  source regardless of the requirement, and a git dep carries no registry
  requirement to widen. **Note for whoever retires them:** their comments still
  say `zencodec-testkit` is unpublished; it published as `0.1.0`, so both the
  git dev-dep and the tag pin that exists to unify with it can become plain
  registry deps (`zencodec-testkit >=0.1.0, <0.3.0`) whenever someone verifies
  the swap. The standing current-plus-next rule is documented in the zencodec
  repo's `CLAUDE.md`.

### Fixed (unreleased)
- **Pushes to `main` now cancel their superseded CI runs.** `ci.yml` keyed its
  concurrency group on `${{ github.head_ref || github.run_id }}`.
  `github.head_ref` is populated only for `pull_request` events, so on a push it
  was empty and the group fell through to `github.run_id` — unique per run, so no
  two pushes ever shared a group and `cancel-in-progress` could never fire. Every
  push started a full matrix that ran to completion even when several commits
  landed seconds apart. Now keyed on `${{ github.ref }}`, which is set for both
  event types, so PR cancellation is unchanged and consecutive pushes supersede
  each other.
- **Dev builds resolve again: carry the sibling's `zenanalyze` patch.** zenjpeg
  `147444fe` (2026-08-29) moved its `zenanalyze` dep from a git rev pin to a
  crates.io VERSION (`0.2.0`) resolved through a `[patch.crates-io]` at the
  *zenjpeg* workspace root, so one patch unifies the `zenanalyze_api::Offer`
  contract type across every codec instead of a dozen rev pins. A dependency's
  patch table is invisible when that dependency is consumed as a path dep, so
  zenjxl's path-patched `zenjpeg` started asking crates.io for
  `zenanalyze ^0.2.0` — which does not and will not exist there (registry
  latest is `0.1.0`; the crate's 0.1.x API freeze means the `hdr` shape only
  ever lives on git). Every zenjxl build, and every CI job, failed at
  resolution with *"candidate versions found which didn't match: 0.1.0"*.
  Fixed by carrying the same patch here —
  `zenanalyze = { git = "https://github.com/imazen/zenanalyze" }` — the exact
  shape and reason as the existing `butteraugli` patch entry. Git rather than
  a path because CI clones jxl-encoder / butteraugli / zenjpeg /
  zenjxl-decoder but not zenanalyze, and a git source needs no checkout.
  `zenanalyze-api` is deliberately left unpatched: it is optional in zenjpeg
  (reached only via `target-zq` / `__picker-research`, neither enabled here)
  and absent from this graph, so patching it would emit a
  "patch was not used in the crate graph" warning on every build.
- **Encode memory limits now flow into jxl-encoder's honest pre-flight**
  (codec memory plan wave 4). The zencodec adapter previously (a) checked
  `ResourceLimits::max_memory_bytes` against the `w*h*bpp` INPUT buffer — a
  dishonest proxy for the encoder's true peak working set (tens to hundreds
  of bytes per pixel) — and (b) forwarded a `jxl_encoder::Limits` only when
  `max_memory_bytes` was set, dropping the caller's
  `prefer_fallible_allocations` on every encode path. Now a single mapping
  (`to_jxl_encode_limits`) forwards BOTH the memory budget and the
  allocation preference (`AllocPreference::Fallible` →
  `Limits::with_fallible_alloc(true)`) on the one-shot, streaming
  (`push_rows`/`finish`), and animation encode paths (the animation path
  previously forwarded NO limits at all — it now uses
  `encode_animation_with_limits`). The adapter's own memory arm was removed
  from `check_limits` (dimension caps stay adapter-side): the core's
  calibrated size/effort/path/thread-aware `encode_preflight` performs the
  honest admission check, walks the thread count down to fit the budget, and
  rejects — with the `raise the cap via Limits::with_max_memory_bytes` hint
  preserved — only when even the single-threaded estimate exceeds the cap.
  The core's estimate includes the input buffer, so every encode the old arm
  rejected is still rejected (strictly more enforcement). Note the flip
  side: with no explicit `max_memory_bytes`, jxl-encoder's path-aware
  default caps (4 GiB lossy / 8 GiB lossless) now honestly reject very large
  encodes (≳50 MP lossy e≤6 / ≳30 MP e7 / ≳15.7 MP lossless-e7) — callers
  with real budgets must set `ResourceLimits::max_memory_bytes`, which this
  change forwards. Tests: `encode_memory_cap_delegates_to_core_estimate`,
  `encode_limits_mapping_forwards_budget_and_alloc_preference`,
  `encode_moderate_memory_budget_succeeds`,
  `animation_encode_memory_cap_delegates_to_core`. (a3dfcad)
- `proxy_policy_sweep` example gained its missing
  `required-features = ["encode", "__expert"]` declaration — auto-discovery
  was building (and breaking) it on every non-`__expert` `cargo test`.
  (ec1c3d4)

### Fixed (build)
- **Every resolve unbroken after the sibling's jxl-encoder 0.4.0 release-prep
  bump.** jxl-encoder's main moved its workspace version 0.3.2 → 0.4.0
  (0.4.0 is release-prepped there, not yet tagged or published), so zenjxl's
  `[patch.crates-io]` path entry started supplying a 0.4.0 that no longer
  matched the declared `^0.3.2` requirement — the patch went unused and every
  `cargo metadata`/build, local and CI alike, failed with *"failed to select
  a version for the requirement `jxl-encoder = ^0.3.2`"* (crates.io tops out
  at 0.3.1; 0.3.2 never shipped). Requirement bumped to `0.4.0` in both
  `[dependencies]` and `[dev-dependencies]`; the path patch stays until
  0.4.0 actually publishes. Same requirement-must-track-the-patched-sibling
  trap as the zenjxl-decoder `^0.3.10` → `0.4.0` entry below. (2f72774)

  jxl-encoder 0.4.0's API restructure (its #76) also privatized the
  `container`, `heuristics`, `headers`, and `entropy_coding::ans` module
  paths this crate consumed; all uses now go through the crate-root
  re-exports that replaced them (`append_gain_map_box` /
  `is_bare_codestream` / `is_container`, `estimate_encode` /
  `estimate_encode_threaded` / `encode_threading_info`, the color-encoding
  enums, `ANSHistogramStrategy`) — same items, new paths, no behaviour
  change. The one casualty with no surviving public path is
  `container::wrap_in_container`, which the animation encode adapter used
  to attach EXIF/XMP boxes (the still/streaming paths thread metadata
  through `EncodeRequest`, but the upstream animation API has no metadata
  support): its level-5/no-jbrd/no-jumbf arm is now ported locally as
  `wrap_codestream_with_metadata` in `src/codec.rs` — the box sequence is
  fixed by ISO/IEC 18181-2, pinned byte-for-byte by the new
  `wrap_codestream_with_metadata_layout` test, and validated end-to-end by
  the new `animation_exif_xmp_roundtrip` test (animation + EXIF/XMP →
  container → real decode → metadata and both frames intact; that arm was
  previously untested). (2f72774)
- **`extract_features_multiaxis` builds on any checkout: absolute-path
  `zenanalyze` dep replaced** (#19, 4f3456d). The dev/sweep feature extractor pinned
  `zenanalyze` by an absolute `/home/lilith/...` path — resolvable on exactly
  one machine, unbuildable anywhere else (another user, another OS, CI). Now
  a registry version (`0.2.0`) supplied through the tool's OWN
  `[patch.crates-io]` git entry, the same shape and reason as the root
  manifest's entry (4deac27b): git rather than a sibling path so no checkout
  is required. The tool is a standalone workspace — now explicit via an empty
  `[workspace]` table, like `apidoc/` — so the root's patch table cannot serve
  it; a patch table only applies at the workspace root of the resolving
  workspace. Direct `zenanalyze` (vs the `-api` contract crate) stays:
  legitimate for dev tooling outside the product graph under the 2026-08-28
  sole-contract rule.
- **CI Clippy/Format jobs green again on stable 1.98**: clippy 1.98's new
  `chunks_exact_to_as_chunks` lint (23 sites across `src/decode.rs`,
  `src/codec.rs`, `src/jpeg_lossy.rs`, two tests and the sweep harness —
  `chunks_exact(N)` → `as_chunks::<N>().0.iter()`, identical remainder
  semantics, MSRV 1.93 ≥ 1.88), `manual_is_multiple_of` in
  `examples/fleetbench_repro.rs`, six `collapsible_if` + a doc-list
  indentation in `examples/mem_probe_encode.rs` (which was also the file
  failing `cargo fmt --check`). No behaviour change. (#8, unblocking)
- **The lib did not compile with `decode` enabled** (CI red 2026-08-14..27:
  `cannot find ErrorClass in api`). `src/error.rs` had been written against
  zenjxl-decoder's unreleased 0.4.0 (`jxl::api::ErrorClass`), but the `jxl`
  dependency still required `^0.3.10`, so the `[patch.crates-io]` path entry
  (now at 0.4.0 after the sibling's breaking bump) no longer applied and the
  registry 0.3.10 resolved. The requirement is now `0.4.0` (unpublished; the
  path patch supplies it — drop the patch when it ships). No code changes
  were needed: `cargo check --all-targets` with `parallel,zencodec,__expert`
  is clean against the sibling. (#8)

### Added
- **Alpha axes** (`__expert` sweep surface, #8 item 5): `sweep::AlphaCoding`
  `{Lossless, Quantized(d), Squeezed(d)}` + `LossyVariant::{alpha,
  keep_invisible}` + `LosslessVariant::zero_invisible`, the class-conditional
  preset `SweepAxes::modes_full_alpha()` (`LossyAxes`/`LosslessAxes` too),
  id tokens `-ad<d>` / `-asq<d>` / `-keepinv` / `-zeroinv`, hashed in both
  fingerprints. Curated steps `ad2`/`ad10`/`asq2`/`asq10`/`keepinv`/`zeroinv`;
  `alpha_distance ≤ 1.0` is the neutral (q = 1 ≡ lossless) spelling and is
  kept out of every preset by test. Measured on a 512² sprite (lossy e7 vs
  default): `ad2` −25 %, `ad10` −43 %, `asq2` −66 %, `asq10` −77 %, `keepinv`
  +100..476 %; lossless e7 `zeroinv` −93 % — and byte-identical to the
  default on the same pixels as `Rgb8`. `tests/alpha_axes_class_conditional.rs`
  is the two-sided CI gate (live on-class, inert off-class, alpha-aware
  lossless exactness, neutral spelling pinned); `examples/sweep_validate.rs`
  gains the RGBA leg (sprite + CID22 photo under a soft alpha mask, composite
  ssim2 + alpha MAE, `<out>_alpha.tsv`). The alpha axes are NOT in
  `modes_full` (RGB corpora would report them inert — correctly). Public
  fields added to the `__expert`-gated sweep structs (unstable surface).
- `frac025` lossless probe (`tree_sample_fraction = Some(0.25)` — the e5
  schedule value, stride 4 vs the e7 default's 2 — with
  `tree_max_samples_fixed = Some(0)`), the #8 item 1 re-add, harness-verified
  live on 2026-08-28: bytes differ on 7/8 corpus images at e7 (+2.57 % mean,
  +11.08 % max). `lossless_internal_probes` is 10 entries. (#8 item 1)
- `benchmarks/sweep_validate_jxl_2026-08-28.tsv` (+ `_alpha.tsv`, `.meta`):
  the first corpus-backed harness run since the 2026-08-27 `screenshot512`
  / `lean` change — `lean` differs on 10/48 (image, q) pairs. (#8 item 3)
- `tests/parallel_determinism.rs` (`--features parallel`): threads 1 vs
  2/4/ambient must be byte-identical — lossy e7/e9, lossless e9 (default),
  and every explicit `SectionedTrees` mode (`Off`/`On`/`Hybrid`) at
  e5/e7/e9. Confirmed via `JXL_DBG_PARALLEL_TREE=1` that the parallel
  tree-learning fork is actually taken. **Finding:** the default
  `SectionedTrees::Auto` is thread-DEPENDENT at lossless e≤7 on `parallel`
  builds (upstream policy, `Auto@1 ≡ Off`, `Auto@N>1 ≡ On`; e7 265,500 B vs
  279,016 B on the test image) and `sectioned_trees` is not in the sweep
  fingerprint — documented in `docs/VARIANT_GENERATION.md` §4 as an open
  policy decision; that case is not asserted. (#8 item 4)
- `examples/sweep_validate.rs` corpus gains `screenshot512`, a synthetic
  screenshot that is screenshot-class by jxl-encoder's own W44-164
  discriminator, and the `lean` (LeanFaster-vs-Zenjxl) stratum is now
  hard-checked for inertness like every other axis step — the soft-exemption
  is retired. `tests/lean_strategy_diverges.rs` (`__expert`) pins both facts:
  class membership (`flat_color_block_ratio` inside the calibrated
  0.36–0.907 band) and `vd-e7_zen_def_q*` ≠ `vd-e7_lean_def_q*` bytes at
  every harness quality point (measured: all six differ). The harness
  itself still needs a corpus-backed re-run to land a dated TSV. (#8 item 3)

### Documentation
- `src/sweep.rs` module docs + `docs/VARIANT_GENERATION.md` brought back in
  line with the code for the #8 follow-ups: `palette_colors` is a real
  lossless axis (since 2026-07-02), not an excluded one; `tree_sample_fraction`
  IS consumed upstream now (a ≤ 0.5 probe is owed a harness liveness run,
  not "plumbing"); the fingerprint under-merge is handled by
  `encode_fingerprint` over upstream's public `resolved_profile()`; and the
  `chroma_subsampling` gate no longer cites the closed PR #47 as an open
  tracker. (#8)

### Added
- Wired the zencodec-testkit `check_decode_truncation_series` EOF/truncation
  conformance check into the decode test suite (`tests/truncation_series.rs`),
  gated `#![cfg(all(feature = "zencodec", feature = "encode", feature = "decode"))]`
  and run by CI's `--all-features` job. `zencodec-testkit` is git-pinned (still
  unpublished, tag `v0.1.26`) to the same release the `zencodec`
  `[patch.crates-io]` entry also points at, so both resolve to one unified
  `zencodec` crate.

### Changed
- Adopted zencodec's two-level origin-first `ErrorCategory` taxonomy
  end-to-end: `CategorizedError::category()` now introspects the *foreign*
  decode/encode errors' own sub-variants instead of blanket-folding them —
  `JxlError::Decode` matches on `jxl::api::Error::kind()`'s `ErrorClass`
  (`InvalidBitstream`/`Unsupported`/`LimitExceeded`/`OutOfMemory`/
  `Cancelled`/`Io`/`OutputConfiguration`/`Internal`) instead of always
  reporting `Malformed`, and `JxlError::Encode` matches on
  `jxl_encoder::EncodeError`'s own variants instead of always reporting an
  internal bug. A caller-request-origin `EncodeError` (bad config, an
  unsupported pixel layout) previously read as a producer-side `Internal`
  fault; it now reports `Request(Invalid(Parameters))` /
  `Request(Unsupported(PixelFormat))` as appropriate.

### Fixed
- Truncated/incomplete JXL input was mis-categorized as
  `ErrorCategory::Request(RequestError::Invalid(InvalidKind::Parameters))`
  (a caller-fault 4xx) instead of
  `ErrorCategory::Image(ImageError::UnexpectedEof)`. The decoder's
  `ProcessingResult::NeedsMoreInput` (definitionally "needs more bytes") was
  mapped to `JxlError::InvalidInput` at six one-shot decode sites — four in
  `decode.rs` (header/frame/pixels) plus two in `codec.rs`'s streaming
  animation decoder that the first pass missed (same audit, same bug, found
  while wiring the taxonomy reshape). Added a dedicated `JxlError::UnexpectedEof`
  variant (additive — the enum is `#[non_exhaustive]`), routed all six
  `NeedsMoreInput` arms to it, and mapped it to
  `ErrorCategory::Image(ImageError::UnexpectedEof)`. Surfaced by the
  truncation-series check.
- `JxlError::OutOfMemory` split out from `LimitExceeded` (bug #21, `3eb19ac`):
  allocation failures and size-computation overflows (`alloc_util`'s
  `try_reserve_exact` OOM path, `decode::checked_buf_size`'s `checked_mul`
  overflow, `codec.rs`'s RGB-capacity-overflow check) now report
  `ErrorCategory::Resource(ResourceError::OutOfMemory)` instead of being
  folded into `Resource(ResourceError::Limits(LimitKind::Memory))`, matching
  the zenjpeg `AllocationFailed`/`SizeOverflow` precedent. Genuine
  caller-configured caps (`zencodec::ResourceLimits` checks,
  `JxlLimits::validate`) are unchanged and still report `Resource(Limits(_))`.
- `JxlError::LimitExceeded`'s category hardcoded `LimitKind::Memory` for
  every one of the ~15 `zencodec::ResourceLimits` call sites, regardless of
  which cap (dimensions/frames/input size/output size/memory) actually
  fired. `LimitExceeded` now carries the real `LimitKind`, read from the
  triggering `zencodec::LimitExceeded::kind()` at each construction site (or
  set directly for zenjxl's own `JxlLimits::validate` pixel/memory checks).
- `finish()` called before any rows or frames were pushed (both the
  one-shot streaming encoder and the animation encoder) categorized as
  `Request(Invalid(Parameters))` (`JxlError::InvalidInput`) — a caller-fault
  parameter issue — when it is a call-sequencing violation (the operation
  was invoked out of sequence, not given a bad value). Added
  `JxlError::InvalidState` (additive) and rerouted both sites; now
  categorizes as `Request(Invalid(InvalidKind::State))`.
- A header-reported JXL dimension overflowing `u32` (`decode::dim_to_u32`)
  and a `ReconstructHdr` gain-map bundle's unparsable embedded `jhgm`
  ISO 21496-1 metadata both categorized as `Request(Invalid(Parameters))`
  (`JxlError::InvalidInput`) even though the values came from decoding the
  bitstream/container, not from a caller parameter. Added
  `JxlError::MalformedImage` (additive) and rerouted both sites; now
  categorizes as `Image(ImageError::Malformed)`. Two adjacent
  `ReconstructHdr` sites (an unsupported gain-map codestream pixel format,
  and `ultrahdr-core`'s `apply_gainmap` failure) were reviewed but left as
  `InvalidInput` — reclassifying them needs a third new variant plus
  `ultrahdr-core` error-semantics research, out of scope for this pass.

### Documentation
- README overhaul: full badge row (CI/crates.io/lib.rs/docs.rs/MSRV/license),
  documented the `jpeg-lossy`, `reconstruct-hdr`, and `__expert` features,
  refreshed the crosslink footer, and split a badge-free `README.crates.md` for
  crates.io (`readme = "README.crates.md"`).

### Changed
- **zencodec trait impls return `At<CodecError>` — the envelope (Pattern B)**
  (PR #16, error-taxonomy, merged as `30778c4`). All eight `zencodec` trait impls behind the
  `zencodec` feature (`EncoderConfig` / `EncodeJob` / `Encoder` /
  `AnimationFrameEncoder` / `DecoderConfig` / `DecodeJob` / `Decode` /
  `AnimationFrameDecoder`) now use `type Error = At<zencodec::CodecError>`
  instead of `At<JxlError>`, so a generic consumer recovers the `ErrorCategory`
  *and* the codec name (`"zenjxl"`) **through `Dyn*` dispatch + `Box<dyn Error>`
  erasure** — `None` under the old typed error, `Some` now (forcing test
  `codec::tests::dyn_dispatch_preserves_category_and_codec_through_erasure`).
  `JxlError` (+ its `CategorizedError` impl) is kept as the recoverable detail
  and category source; the new `From<JxlError> for At<CodecError>` bridge wraps
  bare native values, and already-located `At<JxlError>` internals convert once
  at each trait boundary via `CodecError::of` (internal `?` sites untouched).
  The native `decode` / `probe` / `encode*` API is **unchanged** — it keeps the
  typed `At<JxlError>`. Breaking for code that named the trait impls' associated
  `Error` type.
- deps: migrate to published zencodec 0.1.24 estimate API; drop the temporary
  `[patch.crates-io] zencodec = { git, rev = "0f71295" }` pin (the `estimate`
  API is now on crates.io). The `estimate_encode_resources` mapping in
  `src/codec.rs` follows the refined `ResourceEstimate` API:
  `ResourceEstimate::new(peak, time_ms as u64)` (wall_ms is now `u64`),
  `.with_peak_max(max)` (replaces the dropped `.with_peak_range(min, max)`),
  the `.with_output_bytes(..)` call is gone, and
  `ThreadingInformation::parallel(max_efficient_threads)` is now 1-arg.

### Added
- **`zencodec::CategorizedError` adopted on `JxlError`** (error-taxonomy, PR
  zencodec#103). `codec_name()` returns `Some("zenjxl")`; `category()` totally
  maps every variant to one `ErrorCategory`: `Decode` → `MalformedImage`,
  `ProgressiveRejected` → `PolicyRejected`, `Encode` → `Internal`,
  `InvalidInput` → `InvalidParameters`, `LimitExceeded` →
  `LimitsExceeded(LimitKind::Memory)`, `OutOfMemory` → `OutOfMemory` (split
  from `LimitExceeded`, see *Fixed* above), `Sink` → `Io(opaque)`, with
  `Cancelled` and `UnsupportedOperation` delegating to the zencodec cause
  type's own `category()` (cancelled-vs-timed-out,
  operation-vs-pixel-format). New `error::categorized_error_tests` covers the
  per-variant mapping. **TEMP**:
  builds against `[patch.crates-io] zencodec = { git, branch =
  "cancellation-classification-99" }` until zencodec 0.1.26 ships #103; drop the
  patch and bump the `zencodec` dep at that point.
- **`AllocPreference` honored at untrusted decode allocations** (3-mode,
  per-site). The wrapper-owned output buffers — the single-image output buffer
  (`src/decode.rs`), the per-animation-frame buffer, and the recursive
  gain-map sub-image buffers (`src/codec.rs`) — are all sized from the
  untrusted header dimensions, so they default to the *fallible* `try_reserve`
  path (graceful `JxlError::OutOfMemory` on a forged header, see *Fixed*
  above) and honor
  `zencodec::AllocPreference` (`Fallible`/`Infallible` override; `CodecDefault`
  keeps the site default). Threaded from
  `ResourceLimits::prefer_fallible_allocations` at the zencodec decode boundary;
  the direct `decode*` API is unchanged (passes `CodecDefault`). New
  `src/alloc_util.rs` (the `resolve_fallible`/`alloc_zeroed` 3-mode helpers).
  The heavy VarDCT/modular pass buffers live in the `zenjxl-decoder`
  dependency and are out of this preference's reach (deferred follow-up).
- **`JxlDecoderConfig::estimate_decode_resources`** — overrides the
  `zencodec::DecoderConfig` default with a JXL-shaped heuristic (output buffer
  + VarDCT/modular working set + fixed entropy/context overhead), reported
  SERIAL and core-adjusted via `ResourceEstimate::at_cores`. Mirrors the
  existing `estimate_encode_resources`.
- vCPU-aware resource estimation via zencodec's unified `estimate` API:
  `JxlEncoderConfig::estimate_encode_resources(&ImageCharacteristics, &ComputeEnvironment)`
  (overrides the `zencodec::EncoderConfig` default, behind the `zencodec`
  feature) returns a core-adjusted `ResourceEstimate`. Maps `jxl-encoder`'s
  native `heuristics::estimate_encode` + `encode_threading_info` onto the
  shared `zencodec::estimate::{ResourceEstimate, ThreadingInformation}` at the
  boundary — `jxl-encoder` core stays standalone (keeps its own threading
  model; no zencodec coupling).
- **Sweep: `scalar_dense` preset + compute-budget constraint** (`src/sweep.rs`,
  `encode`+`__expert`; VARIANT_GENERATION patterns 17–18). `SweepAxes::scalar_dense()`
  emits dense isolated single-axis ladders for trained scalar heads: the **full
  effort ladder e1–e10** (filling the `e4`/`e6`/`e8` that `modes_full` skips), an
  8-point `k_ac_quant` ladder, and `fine_grained_step`. New
  `SweepBuilder::with_max_deviations(1)` keeps main-effects only.
  `compute_tier(&SweepVariant)` returns the effort level and
  `SweepBuilder::with_compute_limit(max)` caps a sweep by effort
  (`with_compute_limit(5)` = "sweep e ≤ 5"), with dropped cells reported in
  `SweepPlan::compute_tier_skipped`. All additive, behind `__expert`.

### Fixed
- **Preserve the decoder/encoder `At` trace across the codec boundary** and fix
  the `E0308` compile error from the `zenjxl-decoder` `At<Error>` bump (decoder
  `b1be322`: `process()` now returns `Result<_, At<jxl::api::Error>>`). The 7
  decode sites and 4 encode sites flattened the inner error (`JxlError::Decode(e)`
  with `e: At<Error>`, or `JxlError::Encode(e.decompose().0)` which dropped the
  trace). They now use `whereat`'s trace-preserving conversions: the direct
  decode site and all encode sites use `.map_err_at(JxlError::from)` /
  `.map_err_at(JxlError::Encode)`; the 6 sites routed through the
  `ProgressiveRejected`-special-casing `map_err` helper use
  `.map_err(|e| e.map_error(map_err))` (runs the helper on the inner error while
  keeping the `At` trace frames). The callee's location frames now survive into
  `At<JxlError>` instead of being discarded.

### Documentation
- README: fixed the decode/error snippets so they compile against the real API
  (closes #9) — replaced the non-existent `err.location()` with `err.full_trace()`
  and the non-existent `PixelBuffer::contiguous_bytes()` with
  `as_contiguous_bytes()`, and documented that `max_memory_bytes` also caps the
  decoder's live allocations (not just the output-size estimate). Added
  `tests/readme_examples.rs`, a CI-exercised compile-check of every README
  snippet so they can't silently rot again.
- README: documented how to read pixels back out of the decoded `PixelBuffer`
  (the `zenpixels-convert` `to_rgba8().copy_to_contiguous_bytes()` chain for
  packed RGBA8, plus `into_vec()`/`contiguous_bytes()`/`descriptor()` for the
  native layout); added an **Install** section (`zenjxl = "0.2.1"` — the crate
  is published, the old "not published to crates.io" note was wrong); fixed the
  **Encode** example, which never compiled (`encode_rgb8(rgb, w, h, distance)`
  is not a real signature — the convenience fns take an `imgref::ImgRef`) by
  switching it to the raw-bytes `LossyConfig`/`LosslessConfig` `encode(pixels,
  w, h, PixelLayout)` path; and stated the JXL **distance** convention
  (LOWER = better) with the `calibrated_jxl_quality` → `quality_to_distance`
  mapping. Found via an insulated external-developer usability test of the
  published 0.2.1 README.

### Added

- **SCALAR sweep-axis ladders** for the dense-sweep program (zenmetrics
  `docs/PLAN_SWEEPS.md` §5 gaps; `zenpicker-train --scalar-axes` heads), as
  eight new entries in the `__expert` internal-probe registry (d83b1afc):
  `k_ac_quant` SCALAR ladder `{0.575, 0.65, 0.88, 1.0}` around the 0.765
  libjxl default (0.65 = the jxl-encoder#25 measured value; the axis is the
  sanctioned follow-on C learned-dispatch route); `fine_grained_step` SCALAR
  probes `{1, 3}` (4/8 proven structurally dead — the non-aligned 32×32
  pass's `(cy|cx) % 4 == 0` skip makes multiple-of-4 steps a no-op, pinned
  by test); `entropy_mul_table` presets `screenshot_suppressed()` +
  `high_d_photo_smooth_suppressed()` alongside `experimental()`. All three
  knobs were already fingerprint-hashed; ids/parser/budget-ladder pick the
  values up via the registry. Harness re-run fully green, all probes live
  (`benchmarks/sweep_validate_jxl_2026-06-12.tsv`).

- **`DecodePolicy::allow_progressive` now gates JXL during decode** (zencodec
  adapter). The decode path wires the caller's policy into the decoder's
  `JxlDecoderOptions::reject_progressive`: with `allow_progressive ==
  Some(false)` a progressive codestream (multi-pass or LF frame) is rejected at
  the first frame header with the new `JxlError::ProgressiveRejected`; `None`
  and `Some(true)` decode as before. Both the single-image and animation decode
  paths honor it; `probe`/`JxlBasicInfo` are header-only and intentionally
  untouched. Depends on the unreleased `zenjxl-decoder` `reject_progressive`
  option (path-patched until 0.3.11). Tests in `tests/progressive_policy.rs`.

- Pattern 7 (cell ids as durable identity): `sweep::variant_from_cell_id`
  reconstructs the exact `SweepVariant` from a cell id alone — both
  grammars (vd-/mod-), `_q` tokens resolved through the same calibrated
  distance chain the planner used, internal-params labels via the new
  registry lookups (`lossy_params_by_label` / `lossless_params_by_label`;
  `"def"` + every curated probe). Content-hashed `custom#…` bundles and
  unknown labels error (not self-describing). Grammar-totality test:
  every planner-emitted id (canonical + alias, q- and d-grids) parses
  back fingerprint-identical. Unblocks checklist step 8 (zenmetrics
  executor wiring).


- **Native `ReconstructHdr` behind the new `reconstruct-hdr` feature**
  (zencodec adapter): `GainMapRender::ReconstructHdr` now applies jhgm gain
  maps natively instead of downgrading to `Components`. ISO 21496-1
  headrooms decide the direction — an HDR-base bundle (JXL-typical) returns
  the base, which already carries its own HDR signaling; an SDR-base bundle
  gets the gain map applied via `ultrahdr_core::gainmap::apply_gainmap` into
  linear f32 (or f16 when preferred) RGBA, with `target_headroom: None`
  reconstructing at the gain map's encoded maximum and the output
  `ImageInfo` carrying a derived content-light-level + mastering-display
  envelope. `DecodeCapabilities::reconstructs_hdr()` flips to `true` under
  the feature; without it the downgrade-to-Components behavior is unchanged.
  Malformed jhgm metadata or an unsupported gain-map form errors — never a
  silent SDR fallback. New optional dep: `ultrahdr-core 0.5.0`
  (registry; jhgm parameter parsing stays in zencodec). Tests
  `reconstruct_*` in `tests/gain_map_render.rs` cover apply, headroom clamp,
  HDR-base passthrough, and the feature-off downgrade.
- **Variant generation (`__expert`): sweep planner + fingerprints + plan
  introspection**, porting zenjpeg's `VARIANT_GENERATION.md` patterns
  (see `docs/VARIANT_GENERATION.md` for the jxl adoption + the
  dominance/trial/metric audit). `zenjxl::sweep`: mode-discriminated
  `LossyVariant`/`LosslessVariant` (knobs live on the mode that uses
  them), `SweepAxes` × `QualityGrid` → deduplicated, main-effects-first
  `SweepPlan` with a budget ladder and no-silent-caps drop reporting,
  and an FNV-1a byte-identity `fingerprint` over resolved state (the
  generic-quality calibration plateau q ≤ 20 → distance 8.5 dedupes five
  step-5 grid points per stratum). `JxlEncoderConfig::resolve_plan()` →
  `JxlEncodePlan::{Lossy,Lossless}` reads the same stored upstream
  config the encode consumes (no second resolution implementation);
  lossless plans report dead knobs. Empirical harness
  `examples/sweep_validate.rs` (inert-step / fingerprint-contract /
  lossless-roundtrip-exactness / ordering hard gates), results in
  `benchmarks/sweep_validate_jxl_2026-06-10.tsv`. New `__expert`
  re-exports: `EncoderStrategy`, `ProgressiveMode`, `RctType`,
  `ANSHistogramStrategy`. The maiden harness run found jxl-encoder#68
  (e9+ lossless emitted undecodable bitstreams — TWO independent
  causes, both root-caused via the harness's bisect trail and fixed
  upstream same-day: mid-group ref-property stride truncation in
  `5eefe5f7`, and spec-divergent group_id stream numbering in
  `329f207d`, the latter exposed by the harness re-run after the first
  fix; final harness run fully green against the stock published
  decoder) and jxl-encoder#69 (lossless
  lz77/lz77_method deliberately dropped by the multi-group section
  writer, fraction stride-quantized, palette/patches unimplemented on
  the lossless path — setter docs truthed upstream, issue rescoped to
  the wiring work), plus five mis-curated probes fixed from the run's
  evidence (see docs/VARIANT_GENERATION.md §6).

- Versioned public-API surface snapshot at `docs/public-api/zenjxl.txt`,
  regenerated on every `cargo test` by `tests/public_api_doc.rs`
  (`ZEN_API_DOC=check` verifies in CI's clippy job, `=off` skips); justfile
  recipes `api-doc` / `api-doc-check`.
- `zencodec::GainMapRender` wired through the decode trait path (job builder
  `with_gain_map_render` + trait/dyn parity): `BaseOnly` (default) attaches
  nothing; `Components` recursively decodes the jhgm gain-map codestream
  (same resource limits as the base decode) and surfaces BOTH
  `zencodec::decode::DecodedGainMap` and the raw `GainMapSource`;
  `ReconstructHdr` downgrades to Components per the zencodec contract
  (zenjxl surfaces, it does not apply — `reconstructs_hdr()` stays false).
  Unknown future modes error. Tests `tests/gain_map_render.rs` build the
  jhgm fixture in-test via jxl-encoder's `hdr-gainmap` (new dev-dep
  feature).
- zencodec 0.1.21 color-emit + metadata-policy adoption: `resolve_jxl_color` drives the ICC-vs-enum-color decision through `resolve_color_emit`; resolved CICP lowers to the codestream enum `ColorEncoding`; JPEG→JXL `Reencode` recompression preserves the source ICC instead of relabeling sRGB. Deps bumped to published zencodec 0.1.21 / zenpixels 0.2.11; butteraugli lock 0.9.0→0.9.3 (73d0791b).
- Native HDR decode signaling: decode-side output descriptors (probe `output_info` and full decode) carry the transfer function and primaries from the codestream CICP — a BT.2100-PQ JXL decodes as a PQ/BT.2020-tagged buffer. This also corrects the blanket `_LINEAR` claim on f32 output: when CICP is present the decoder renders into the signaled encoding for every depth (linear-sRGB float fallback only applies to XYB images with ICC-only profiles). Test `decode_descriptor_carries_cicp_pq_hdr`.

### Changed
- `JxlEncoderConfig::validate()` now rejects `with_noise(true)` combined
  with lossless mode (`ValidationError::NoiseInLosslessMode`, additive
  `#[non_exhaustive]` variant): noise synthesis is a lossy-VarDCT
  feature and was a silent no-op under the modular path. Generic
  quality knobs under lossless remain tolerated (zencodec pipelines set
  quality before toggling lossless) and are reported via
  `resolve_plan()`'s `inert_knobs` instead.

### Fixed
- CI: clone the `[patch.crates-io]` siblings (jxl-encoder, zenjpeg) at the paths the patch section names; the old workflow cloned to `../jxl-encoder--expert` and perl-stripped inline path deps, so every job failed manifest resolution since the patch section landed (39ac6266). The expert-forwarding red that note originally carried (`lossless_expert_override_propagates_through_zenjxl`, imazen/jxl-encoder#67) was fixed upstream and the test passes — verified locally 2026-06-11 across multiple full-suite runs.

- **`jpeg-lossy` feature: lossy JPEG → JXL recompression closed loop**
  (`zenjxl::jpeg_lossy`). Drives a perceptual-quality **target** by bisecting a
  quality knob and scoring each candidate **in-process** (encode → decode →
  score) — zenjxl is the natural home because it deps both the encoder and the
  decoder. Two paths + a router via `JpegRecompressMethod`:
  - `Coarsen` — PreserveJxl coefficient-domain coarsening (jxl-encoder); best at
    gentle / near-lossless targets.
  - `Reencode` — full VarDCT pixel re-encode (reuses the lossless-transcode
    pixels as input, so both paths score against the same reference); best at
    medium / aggressive targets.
  - `Auto` (default) — the **router**: run both to the target and keep the
    smaller; beats either single path (content/target-dependent crossover).

  Entry points: `recompress_jpeg_lossy(jpeg, method, target, higher_is_better,
  scorer, effort)` (main), `recompress_jpeg_lossy_relative` (Coarsen
  convenience), `recompress_jpeg_coarsen` (explicit-scale, no loop).
  Metric-agnostic: the caller supplies a scorer callback over decoded RGB8, so
  the same loop hits a zensim-A / cvvdp / butteraugli target.

  Relative vs inferred targets via `QualityTarget` +
  `recompress_jpeg_lossy_target`:
  - `Relative` — distortion vs the source's own pixels (precise, measured).
  - `Inferred` — quality vs the unknown original, with the **achievability
    clamp**: an absolute target *better* than the source's floor is unreachable
    (you can't recover discarded detail), so the lossless transcode (the floor)
    ships — the dominant inferred byte win. Reachable targets aim at the
    caller-supplied `relative_target`.

  Preliminary helpers (clearly marked, NOT production-calibrated — N=5 CID22
  starting table pending a proper sweep): `predict_inferred_floor` (reads source
  IJG quality via `zenjpeg::detect` and interpolates the floor table per
  `InferredMetric`) and `QualityTarget::inferred_preliminary` (wires
  detect → floor → additive relative_target). Unreachable targets (and any path
  that can't reach the target) fall back to the lossless-transcode floor.
  Validated by `tests/jpeg_lossy.rs` (8/8). See the RD strategy in jxl-encoder's
  `docs/JPEG_LOSSY_RECOMPRESSION.md`.

### Changed
- Bump `jxl-encoder` dep to 0.3.2 (lossy-JPEG recompression API) + add `zenjpeg`
  0.8.7 (optional, `jpeg-lossy` only — source-quality detection for the inferred
  floor predictor). 0.3.2 and `zenjpeg` 0.8.7 are not yet on crates.io, so
  `[patch.crates-io]` redirects both to the local siblings (the same pattern
  jxl-encoder uses for its unpublished `zenjpeg` dep). Builds now require the
  sibling checkouts until the chain is published.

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
