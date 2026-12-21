# Two native JPEG XL codecs and a thin zenjxl facade

Use `zenjxl` for a tested combination of encoder and decoder versions,
common defaults and a short import path. Each native crate should be
usable on its own, including its optional `zencodec` implementation.
This document describes the migration. The [feature table](../README.md#feature-flags)
describes the current build.

## Ownership

| Crate | Responsibility |
| --- | --- |
| `jxl-encoder` | Native settings, encode jobs, operating points, estimates, analysis, lossless trials, adaptive RDO, closed-loop quality and size targeting, JPEG recompression and encode progress |
| `zenjxl-decoder` | Probe, container inventory, decode admission and estimates, incremental input, composited animation, color, orientation, gain-map reconstruction and decode progress |
| `zenjxl` | Select compatible versions and features, re-export native APIs, preserve established convenience calls and translate errors or types where stability requires it |

A search that decodes its own candidates still belongs to the encoder.
It knows which transforms can be reused, how to score candidates and
when to stop. An optional decoder dependency or a caller-supplied
evaluator can provide reconstruction. Keep ordinary encoding independent
of the decoder. Neither native crate should depend on the facade.

Keep metadata rewriting beside the container parser. Extract a small
shared container crate only if both native crates need it independently.
Keep benchmark grids, string identifiers and calibration experiments in
tooling. Runtime policy should use typed native settings.

### Compatibility contract

Direct re-exports preserve type identity and expose upstream breaking
changes. Use them for native and expert APIs. For supported application
entry points, keep the existing paths, signatures and error behavior.
Use a private-field wrapper only where a type must evolve independently
or an existing trait implementation needs a local type. Implement the
optional codec traits beside the native types that own the jobs.
Forward through compatibility wrappers without resolving settings twice.

Test the paired dependency graph for a single identity of each shared
pixel and codec contract. Pin unpublished revisions for development.
Before publishing, raise minimum versions to the first compatible
registry releases and build an external consumer without patches.

## What callers use

| Task | Entry point |
| --- | --- |
| Extract dimensions and color without rendering | `probe` or a configured decode job |
| Encode or decode one image with limits | `JxlEncoderConfig` or `JxlDecoderConfig` followed by a job |
| Supply strips of pixels | A declared row encoder |
| Feed a network stream | `JxlIncrementalDecoder` |
| Preserve exact frame timing | Animation frame jobs |
| Control codec-specific tools directly | Native `LossyConfig`, `LosslessConfig` and decoder options |

Today the config and job adapters require the `zencodec` feature. Consider enabling
them by default after the feature and consumer checks below. The crate already depends on
`zencodec`. Keep `encode` and `decode` independently selectable. Keep
multicore operation enabled by default in both directions, with explicit
sequential operation for callers that parallelize across images. Keep CMS
available by default for color-managed decode.

Keep the existing convenience functions and native re-exports working.
Use the job API in examples that need stride, metadata, limits or
cancellation. Avoid adding another family of functions for combinations
of bit depth, channel order and input ownership.

### A working example

This example uses `encode`, `decode` and `zencodec`. Follow the
[workspace setup](../README.md#install) so `zencodec` and `zenpixels`
resolve to the same types in the app and the adapter. Two RGB
pixels occupy six bytes of each eight-byte input row. The four padding
bytes must never become image data.

```rust
use std::borrow::Cow;
use zencodec::decode::{Decode, DecodeJob, DecoderConfig};
use zencodec::encode::{EncodeJob, EncoderConfig, Fidelity};
use zenjxl::{JxlDecoderConfig, JxlEncoderConfig};
use zenpixels::{PixelFormat, PixelView};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let rgb = [255, 0, 0, 0, 255, 0, 17, 17, 0, 0, 255, 0, 0, 0, 17, 17];
    let format = PixelFormat::RGB8_SRGB;
    let view = PixelView::new(&rgb, 2, 2, 8, &format)?;
    let config = JxlEncoderConfig::new().with_fidelity(Fidelity::Lossless);
    let file = config.job().encode(view)?;
    let output = JxlDecoderConfig::new()
        .job()
        .decoder(Cow::Borrowed(file.data()), &[format])?
        .decode()?;
    assert_eq!(output.pixels().row(0), &rgb[..6]);
    assert_eq!(output.pixels().row(1), &rgb[8..14]);
    Ok(())
}
```

## Resolve a request once per job

The encoding adapter currently stores both a native mode and the settings
used to rebuild it. The operating point and estimate resolve effort from
image characteristics. Execution gets the threading policy from the job
and resolves effort when the dimensions are known. These decisions become
harder to keep consistent when work can stop early.

Put one resolver in `jxl-encoder`. Keep the config reusable
across images. The job owns metadata, resource limits and the progress
handle. The encoder owns the resolved native settings and any buffers
that must live through finish.

1. **Describe intent.** Keep reusable quality, lossless mode, effort,
   decode complexity and explicit JPEG XL overrides in the config. Use
   the existing checked `EncodeParams` conflict rules. An invalid request
   leaves the template unchanged. Keep the original request for reporting.
2. **Bind the input.** Resolve a private native configuration from the
   template, declared dimensions, pixel format, frame count and job
   policy. Run the same resolver for estimates and execution. A preview
   based on incomplete input must identify what is still unknown. Validate
   declarations before accepting pixels. Account for retained buffers
   before admitting native work.
3. **Report the result.** Keep the requested and resolved settings separate
   from the work actually completed. For adaptive jobs report the selected
   effort, trials attempted and accepted, remaining quality constraints,
   and whether the search stopped for diminishing returns, budget or a
   caller request. Never label an unmeasured quality target as achieved.

Decode complexity is independent of encode effort. A caller can spend
more time encoding while still requesting a cheap decode. Generic quality
goes through calibration once. An explicit Butteraugli distance bypasses
that mapping. If a requested metric is approximated by a quality dial,
report the substitution. Lossless selection must preserve required samples,
including hidden color when requested.

Keep `OperatingPoint` as the shared description of resolved settings and
`EncodePlan` as the input retention and output timing contract. The expert
`resolve_plan()` describes a template. It cannot predict a particular
job's memory pressure or final tree choice. A settings fingerprint alone
cannot identify encoded bytes. The input, metadata, encoder build, worker
policy and resource decisions also matter. Timed search can choose a
different winner on another run.

### What happens under memory pressure

A caller requests a lossless still, supplies padded strips and sets a low
memory cap. Both planning and execution use the full canvas dimensions.
The row encoder validates each strip, retains the raster and emits at
finish. Its plan must disclose that retention. Reserve the raster and
other live buffers once, then give the remaining budget to native
preflight. If one worker cannot fit, return a typed limit error. If
preflight reduces the worker count, report the actual choice. At low
effort, automatic tree selection can change the compressed bytes. All
decoded samples must still match.

## Put the search next to the encoder state

`Effort::Adaptive` currently maps pixel count to a native effort. It does
not express a deadline. Preserve its meaning. Keep unsupported work
requests explicit until the native encoder can enforce them.

Sample `zenanalyze` features once when they can change a decision.
Use them to order trials. Flat areas alone can occur in real photographs.

Start optional search with opaque sRGB8 lossy stills. Establish a viable
baseline at the low end of the effort window, then spend bounded work on
promising refinements. Preserve quality constraints when comparing file
size. For lossless candidates require exact samples. A speculative edit
must be reversible until accepted. Reserve memory for rollback and report
what was measured versus estimated. Do not require a decoder dependency
or repeated full-file decoding for ordinary encode-only builds.

### Time, progress and cancellation

Use deterministic work limits by default. Enable time-based decisions
only on request. A soft deadline covers input preparation through final
output. Reserve time for mandatory encoding and finalization before
starting more optional work. Use measured costs to trim the next pass.
If even the baseline takes longer, finish it and report the overrun.

Today decode has progress checkpoints. The encode adapter forwards
`Pulse` as a stop token to native work. Add weighted phases for input,
baseline, optional refinement and output. Report known rows and frames
exactly and revise estimates for search. Count parallel work once. A
successful finish requires a complete result, including container metadata.

| Request | Required behavior |
| --- | --- |
| Continue | Admit optional work within the remaining limits. |
| Finish soon | Stop admitting trials. Discard speculative edits and finalize the best accepted state. If no state exists, complete the minimum valid encode. |
| Cancel | Return the existing cancellation error. Cancellation takes precedence over a pending finish request. |

Proposed calls are `finish_soon()` and `cancel()` on a per-job handle.
Workers share a private atomic state. It can advance from running to
finishing to cancelled, or directly to cancelled. Check before scheduling,
at reversible boundaries and before committing output. A finish request
cannot invent missing input rows,
drop required animation frames or replace bytes already delivered to a
sink. Initially expose this option only for jobs that can retain a
complete candidate. Keep ordinary cancellation available everywhere.

## Preserve decode and streaming guarantees

- Probe, one-shot and incremental decode must agree on dimensions, color,
  orientation and exact sample depth. Reserve the owned output frame in
  the bounded Level 10 still path. Keep animation header limits separate
  from still admission.
- Preserve ICC, CICP, alpha, HDR and auxiliary channel declarations. Apply
  gain maps in stored coordinates before orientation. Reject unsupported
  color interpretations explicitly.
- Keep [row input](declared-rows.md) honest about buffering. Animation
  encoding currently retains frame pixels. Animation decoding can render
  one composited frame at a time after admission. Incremental byte input
  does not imply pull-based row output.
- Keep [inventory](INVENTORY.md), [collections](COLLECTIONS.md), metadata
  rewriting, JPEG recompression, HDR reconstruction and
  [expert sweeps](VARIANT_GENERATION.md) independently selectable.

## Migration and evidence

Land each native implementation before switching the facade. Keep a
forwarding path until existing callers have a tested migration.

1. **RGB8 lossless trials.** Move the expert policy into `jxl-encoder`.
   Preserve the one- and four-candidate paths, first-on-tie rule and
   facade error type. Check padded rows, the 256-color boundary, the
   near-gray threshold, exact bytes against the prior sweep definitions
   and independent pixel round trips.
2. **Operating points and encode jobs.** Move resolution, estimates and
   the optional encode traits together. Compare reported and executed
   settings for stills, rows and animation. Check fingerprints, worker
   limits and size prediction error separately from byte reproducibility.
   Move JPEG recompression and closed-loop helpers behind native calls.
3. **Decode jobs and container operations.** Move the optional decode
   traits, inventory and metadata handling, then incremental, animation
   and HDR paths. Compare each output with its existing counterpart and
   independent decoders. Exercise limits and malformed input.
4. **Adaptive effort.** Compare fixed effort, deterministic windows and
   deadlines across content, sizes, quality targets and worker counts.
   Measure bytes at matched quality, time to first valid result, peak
   memory, deadline overrun and finish latency. Race finish with cancel
   before, during and after a trial. Include a reporting-disabled control.
   Keep automatic trials opt-in until measurements justify a default.
5. **Facade cleanup.** Delete redundant policy and move remaining sweep
   tooling out of the runtime path. Review public API snapshots and test
   default, sequential, encode-only, decode-only, metadata-only and
   WebAssembly consumers before removing any compatibility adapter.
