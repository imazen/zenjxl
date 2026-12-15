# zenjxl design proposal

A caller should be able to ask for a JPEG XL image that preserves the
required samples and color, fits a memory limit, and spends any spare time
making the file smaller. They should be able to find out what the encoder
chose and why it stopped.

Keep the native codecs. Redesign how the wrapper takes a request, plans
work and reports its outcome. This proposal describes a migration. The
[feature table](../README.md#feature-flags) describes the current build.

## What callers use

| Task | Entry point |
| --- | --- |
| Extract dimensions and color without rendering | `probe` or a configured decode job |
| Encode or decode one image with limits | `JxlEncoderConfig` or `JxlDecoderConfig` followed by a job |
| Supply strips of pixels | A declared row encoder |
| Feed a network stream | `JxlIncrementalDecoder` |
| Preserve exact frame timing | Animation frame jobs |
| Control codec-specific tools directly | Native `LossyConfig`, `LosslessConfig` and decoder options |

Today the config and job adapters require the `zencodec` feature. Make
them available by default in the next paired release, subject to the
feature and consumer checks below. The crate already depends on
`zencodec`. Keep `encode` and `decode` independently selectable. Enable
multicore operation for both directions by default, with explicit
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

Use one internal resolver with three stages. Keep the config reusable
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

- **zenjxl** owns request validation, data conversion, metadata, resource
  admission, and forwarding per-job controls. It presents the same
  semantics to one-shot, row and animation callers.
- **jxl-encoder** owns content analysis, candidate selection, reused
  transforms and quantization, rollback and final bitstream writing.
  Sample `zenanalyze` features once when they can change a decision. Use
  them to order trials. Flat areas alone can occur in real photographs.
- **zenjxl-decoder** owns bitstream parsing, rendering and native decode
  checkpoints. The wrapper coordinates input, output, orientation,
  color policy and memory retained outside the decoder.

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

1. Verify multicore and sequential round trips, feature isolation and
   peak memory. Test a standalone consumer with the paired dependency
   graph. Before release, repeat it without workspace patches. Check
   encode-only, decode-only, metadata-only and WebAssembly builds.
2. Move settings resolution behind the existing API. Compare operating
   points, estimates and actual native choices for one-shot, padded rows
   and animation. Preserve existing errors, fingerprints and deterministic
   bitstreams for unchanged settings. Review the public API diff.
3. Add encoder progress and optional early finish once native support is
   available. Test requests before the first candidate, mid-trial, during
   commit and at finalization with a controllable clock. Race finish with
   cancellation. Independently decode every successful test output.
4. Compare fixed effort, deterministic windows and deadlines across image
   classes, dimensions, quality targets and worker counts. Report size at
   matched quality, time to first valid result, peak memory, prediction
   error, deadline overrun and finish latency. Include a control with
   reporting disabled. Keep automatic trials opt-in until the measured
   trade-off justifies a default.
