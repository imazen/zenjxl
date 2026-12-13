# JPEG XL declared rows

The shared adapter retains the full raw raster and returns
`OutputTiming::AT_FINISH`. Planning and startup use the same declaration and
report `InputRetention::FullFrame`.

```rust,ignore
use zencodec::encode::{EncodeDeclaration, EncodeJob, EncoderConfig, RowEncoder};

let job = config.job();
let declaration = EncodeDeclaration::new(width, height, pixel_format);
let plan = job.plan_encode(&declaration)?;
let mut encoder = job.row_encoder(&declaration)?;
plan.validate_started(encoder.plan())?;
for strip in strips {
    encoder.push_rows(strip)?;
}
let encoded = encoder.finish()?;
```

Admission checks geometry, the input format, configured dimensions, any
declared exact depth, and the retained Pulse. Every strip must match the
declared width and pixel format and fit within the remaining height. The
adapter checks a declared exact depth against each strip before accepting
its samples. Finish requires the full height.

Rows are accumulated fallibly. The raw payload is checked against resource
limits before append. Native encode preflight checks the codec workspace.
The plan leaves color-carrier and orientation evidence unspecified.

Cancellation at admission, push, and finish retains the caller's reason.
Native code handles checkpoints during encoding. Adaptive effort resolves
from the full declared canvas, independent of how the rows are split.

Run `just declared-rows-check` for row admission, padded one-shot parity,
cancellation, and strict Clippy.
