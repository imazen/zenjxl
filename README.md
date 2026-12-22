# <img src="https://raw.githubusercontent.com/imazen/zenjxl/main/assets/icon.svg" width="32" height="32" align="absmiddle" alt=""> zenjxl

<!-- crates.io:skip-start -->
[![CI](https://img.shields.io/github/actions/workflow/status/imazen/zenjxl/ci.yml?branch=main&style=flat-square&label=CI)](https://github.com/imazen/zenjxl/actions/workflows/ci.yml)
[![crates.io](https://img.shields.io/crates/v/zenjxl?style=flat-square)](https://crates.io/crates/zenjxl)
[![docs.rs](https://img.shields.io/docsrs/zenjxl/latest?style=flat-square)](https://docs.rs/zenjxl/latest/zenjxl/)
[![MSRV](https://img.shields.io/badge/MSRV-1.93-52525b?style=flat-square)](https://github.com/imazen/zenjxl/blob/main/Cargo.toml)
<!-- crates.io:skip-end -->

<a href="#license--support">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="https://www.imazen.io/badges/zenjxl-dark.svg">
    <source media="(prefers-color-scheme: light)" srcset="https://www.imazen.io/badges/zenjxl-light.svg">
    <img alt="Imazen-Supported zenjxl spec plate" src="https://www.imazen.io/badges/zenjxl.svg">
  </picture>
</a>

zenjxl is a JPEG XL encoding and decoding library combining [zenjxl-decoder](https://github.com/imazen/zenjxl-decoder) and [jxl-encoder](https://github.com/imazen/jxl-encoder) with resource limits, cancellation, gain map support, and lossy JPEG → JXL recompression.

zenjxl-decoder is Imazen's fork of [jxl-rs](https://github.com/libjxl/jxl-rs) with additional metadata extraction, gain map parsing, and resource limiting. jxl-encoder is a pure Rust JPEG XL encoder supporting both lossless (modular) and lossy (VarDCT) modes. zenjxl wraps both behind a unified API and provides zencodec integration for use in [zenpipe](https://github.com/imazen/zenpipe) pipelines.

`#![forbid(unsafe_code)]`, `no_std + alloc`, edition 2024.

<!-- crates.io:skip-start -->
The [design plan](docs/DESIGN.md) describes which crate owns each
operation, how existing callers stay compatible and how to round-trip
strided pixels through the paired codecs.
<!-- crates.io:skip-end -->

## Install

```toml
[dependencies]
zenjxl = "0.3"
```

To read decoded pixels back out as packed RGBA8 bytes (see the Decode example),
also add the pixel crates and — for cancellation — `almost-enough`:

```toml
zenpixels = "0.6"               # PixelBuf and PixelFormat
zenpixels-convert = "0.6"       # PixelConvertExt::convert_to_with_peak
almost-enough = "0.4.5"         # a ready-made cancellation token (optional)
```

## Quick start

### Decode

```rust
use zenjxl::{decode, probe, JxlLimits};
use zenpixels::{PeakSource, PixelFormat};

let jxl_bytes: &[u8] = &std::fs::read("photo.jxl").unwrap();

// Metadata-only probe (no pixel decode).
let info = probe(jxl_bytes).unwrap();
println!("{}x{}, alpha={}, gray={}", info.width, info.height, info.has_alpha, info.is_gray);

// Full decode with resource limits. The 3rd arg is a pixel-format preference
// list (`&[zenpixels::PixelFormat]`); `&[]` lets the decoder pick natively.
let limits = JxlLimits {
    max_pixels: Some(120_000_000),                  // 108 MP photos are common
    max_memory_bytes: Some(2 * 1024 * 1024 * 1024),
};
let output = decode(jxl_bytes, Some(&limits), &[]).unwrap();

// Convert the actual decoded layout and color to packed RGBA8.
use zenpixels_convert::{ConvertPolicy, PixelConvertExt};
let rgba: Vec<u8> = output
    .pixels
    .convert_to_with_peak(
        &PixelFormat::RGBA8_SRGB,
        &ConvertPolicy::permissive(),
        PeakSource::Measured,
    )
    .unwrap()
    .into_vec()
    .unwrap();

// Borrow the native pixels or take ownership of their backing storage.
let (w, h) = (output.pixels.width(), output.pixels.height());
let view = output.pixels.as_view();
let format = view.format();                       // layout and active color
let borrowed = view.as_contiguous_bytes();        // Some for tight rows
let native = output.pixels.into_parts();          // storage, stride, origin and HDR metadata
```

**Limits.** `max_pixels` and `max_memory_bytes` both gate up front: before any
frame is decoded the wrapper rejects the image if `width * height` exceeds
`max_pixels`, or if the `width * height * bytes_per_pixel` output estimate
exceeds `max_memory_bytes`. `max_memory_bytes` is *also* forwarded to the
decoder's internal memory tracker, which bounds allocations during the decode
itself — so it caps both the early estimate and the live decode, not just the
output buffer. Pass `None` for `limits` to use the decoder's built-in defaults.

**Dependencies & errors.** Besides `zenjxl`, add `zenpixels` (`PixelBuf`
and `PixelFormat`), `zenpixels-convert` (`PixelConvertExt::convert_to_with_peak`), and `enough`
(cancellation). `decode`/`probe`/`encode_*` return `Result<_, whereat::At<E>>`
(`At<JxlError>`): the `At<…>` adds a build-time source location for logs — print
the error with its captured frames via `err.full_trace()` (a `Display`, e.g.
`println!("{}", err.full_trace())`). Get the underlying error with `err.error()`
(borrow) or `err.decompose().0` (owned — `decompose` also hands back the trace),
then match the `JxlError` enum (it is `#[non_exhaustive]`, so keep a wildcard
arm).

**Cancellation.** `decode_with_options(data, limits, preferred, parallel, stop)`
adds a cancellation token. `parallel: Option<bool>` toggles multithreaded decode
(`None` = default); `stop: Option<Arc<dyn enough::Stop>>` is the token. Build a
real one with `almost_enough::Stopper` (`cargo add almost-enough`):

```rust
use std::sync::Arc;
use zenjxl::{decode_with_options, JxlLimits};

let stopper = almost_enough::Stopper::new();
let watcher = stopper.clone(); // Stopper is Clone; shares the cancel flag
std::thread::spawn(move || watcher.cancel()); // e.g. on a deadline / client disconnect

let limits = JxlLimits { max_pixels: Some(120_000_000), max_memory_bytes: Some(2 * 1024 * 1024 * 1024) };
let stop: Arc<dyn enough::Stop> = Arc::new(stopper);
let output = decode_with_options(jxl_bytes, Some(&limits), &[], None, Some(stop))?;
```

### Encode

```rust
use zenjxl::{LossyConfig, LosslessConfig, PixelLayout, calibrated_jxl_quality, quality_to_distance};

let rgb: &[u8] = &[0u8; 256 * 256 * 3]; // packed RGB8 pixels

// Lossy. JXL is parameterized by butteraugli *distance*, where LOWER = better
// (0.0 = mathematically lossless, ~1.0 = visually lossless, larger = smaller file).
// Map a 0..=100 quality to a distance with the calibrated chain:
//   calibrated_jxl_quality(generic_q) -> native JXL quality (0..=100),
//   quality_to_distance(native_q)     -> butteraugli distance.
let distance = quality_to_distance(calibrated_jxl_quality(85.0));
let lossy = LossyConfig::new(distance)
    .encode(rgb, 256, 256, PixelLayout::Rgb8)
    .unwrap();

// Lossless.
let lossless = LosslessConfig::new()
    .encode(rgb, 256, 256, PixelLayout::Rgb8)
    .unwrap();
```

`PixelLayout` also covers `Rgba8`, `Bgra8`, and `Gray8` (plus 16-bit and
linear-f32 variants). `quality_to_distance` alone maps quality straight to
distance; `calibrated_jxl_quality` first re-maps a libjpeg-turbo-style quality
onto JXL's native quality scale so a given number lands at the same perceptual
level it would in a JPEG encoder. Convenience wrappers
(`encode_rgb8`/`encode_rgba8`/…) exist for the [`imgref`](https://docs.rs/imgref)
`ImgRef<rgb::Rgb<u8>>` pixel types if you already hold those.

### Shared encode parameters

With the `zencodec` feature, use `EncodeParams` with `JxlEncoderConfig` or
`CodecSet`. Checked effort accepts native presets, normalized fixed effort,
and adaptive effort based on canvas pixels and frame count. Modular and
VarDCT both support four standard decode choices, mapped to native
`faster_decoding` tiers 0, 1, 2, and 4. `JxlCustomParams` also exposes native
tier 3, distance, coding mode, progressive passes, EPF, gaborish, and noise.

`try_resolve_operating_point_with` resolves settings without encoding.
`OperatingPoint::apply_to_params` replays the resolved settings against the
same encoder template. Decode cost is a rough single-threaded RGB8 estimate
relative to baseline JPEG. File-size ratios are available at the measured
default effort and tool settings. Row jobs buffer the frame and emit bytes
on completion.

## Features

**Decode** -- `probe()` returns `JxlInfo` with dimensions, bit depth, ICC profile, CICP signaling, EXIF orientation, raw EXIF/XMP bytes, extra channel metadata, HDR tone mapping fields, preview size, and gain map bundles. `decode()` returns a `PixelBuf` with automatic format negotiation. `decode_with_parallel()` enables multithreaded decoding; `decode_with_options()` adds cancellation via `enough::Stop`. With the `zencodec` feature, `JxlDecoderConfig` provides unified native one-shot decode, direct-sink `push_decoder`, sans-I/O `IncrementalDecode` (with batched parallel HF decoding when previews are not requested and opt-in progressive previews), and composited animation decoding with borrowed `how-far` `Pulse` cancellation and progress reporting. Pull-based `StreamingDecode` is not implemented (advertises `false` and returns typed `RowLevelDecode` unsupported). The composited animation iterator performs a zero-pixel header-only admission scan (`scan_frames_only`) on first render to enforce frame-header, frame-count, total-pixel, and animation-duration budgets up front, then decodes one composited frame at a time in O(1)-canvas memory. Pure-Rust [`lcms`](https://crates.io/crates/lcms) color management (`cms` feature) is enabled by default for ICC/CMYK profiles and can be replaced or disabled via `with_cms()` / `without_cms()`.

**Encode** -- Convenience functions for RGB, RGBA, BGRA, and grayscale u8 data in both lossy (VarDCT) and lossless (modular) modes. `calibrated_jxl_quality()` maps a 0--100 quality scale to JXL distance. Container utilities (`append_gain_map_box`, `is_bare_codestream`, `is_container`) for gain map authoring. With `zencodec`, `JxlEncoderConfig` also supports F32 transfer layouts (Linear, PQ, HLG, BT.709) and composited animation encoding via native `EncodeRequest` with exact rational clocks (`tps_numerator` up to `2^30`, `tps_denominator` up to `1024`), CICP/ICC/HDR/EXIF/XMP metadata forwarding, cumulative admission limits, and borrowed `Pulse` cancellation inside native encode work.

**JPEG recompression** -- With the `jpeg-lossy` feature, `jpeg_lossy::recompress_jpeg_lossy_target()` recompresses an existing JPEG to JPEG XL toward a perceptual-quality target. Three paths: coefficient-domain `Coarsen` (re-quantize the source's own DCT coefficients — no re-encode), full `Reencode` (decode and re-encode through VarDCT), and `Auto` (run both to the target, keep the smaller). The closed loop is metric-agnostic — you supply the scorer over decoded RGB8 — so it can target zensim, butteraugli, SSIMULACRA2, or any metric.

**Gain maps** -- Decode extracts `GainMapBundle` from `jhgm` container boxes (ISO 21496-1). Encode can append gain map boxes to existing codestreams. With the `reconstruct-hdr` feature, the zencodec decode adapter applies an SDR-base gain map to reconstruct an HDR image (linear f32/f16 output with a CLL/MDCV envelope) via [zenpixels-convert](https://github.com/imazen/zenpixels).

**HDR metadata** -- `JxlInfo` exposes `intensity_target`, `min_nits`, `relative_to_max_display`, and `linear_below` from the JXL tone mapping header.

## Threading

Encoding and decoding use multicore processing by default. For a single
worker, use `.with_threads(1)` on the native encoder config and pass
`Some(false)` to `decode_with_parallel`. Jobs using the `zencodec`
adapter accept `ThreadingPolicy::Sequential` through `ResourceLimits`.

At efforts 1–7, automatic lossless tree selection can choose different
trees depending on worker count. The compressed bytes may change. The
decoded pixels stay exact. To select the previous feature set, disable
default features and enable `encode`, `decode` and `cms`.

## Feature flags

| Flag | Default | Description |
|------|---------|-------------|
| `decode` | yes | JPEG XL decoding via [zenjxl-decoder](https://github.com/imazen/zenjxl-decoder) (with `brob` compressed metadata) |
| `encode` | yes | JPEG XL encoding via [jxl-encoder](https://github.com/imazen/jxl-encoder) — lossless (modular) + lossy (VarDCT) |
| `cms` | yes | Pure-Rust [`lcms`](https://crates.io/crates/lcms) default color management for XYB+ICC and CMYK (requires `decode`; pluggable via `with_cms`) |
| `threads` | yes | Multithreaded decoding via rayon (requires `decode`) |
| `parallel` | yes | Per-frame parallelism inside the encoder via rayon (requires `encode`) |
| `butteraugli-loop` | no | Perceptual quality tuning during encode (requires `encode`) |
| `jpeg-lossy` | no | Lossy JPEG → JXL recompression to a quality target (requires `encode` + `decode`) |
| `zencodec` | no | Config/Job/Executor trait integration (one-shot, push, native incremental streaming, animation, `how-far` Pulse) |
| `reconstruct-hdr` | no | Native HDR reconstruction from SDR-base gain maps in the zencodec adapter (requires `zencodec` + `decode`) |
| `inventory` | no | Container box/metadata inventory without pixel decoding (requires `zencodec` + `decode`) |
| `collections` | no | Checked multi-frame/layer collection decoding (requires `zencodec` + `decode`) |
| `metadata-rewrite` | no | Codec-owned container metadata rewrite planner via `zenmeta` (no encoder or decoder required) |

> The `__expert` feature forwards jxl-encoder's internal-parameter escape hatch (used for picker training and codec-calibration sweeps). It is private and unstable — anything reachable through it can change without a semver bump, so don't depend on it in production.

## Limitations

- The `encode_rgb8`/`encode_rgba8`/… convenience wrappers are u8-only. The
  `LossyConfig`/`LosslessConfig` `encode()` path and the `zencodec` adapter
  support wider bit depths (16-bit and linear/PQ/HLG/BT.709 f32 layouts via
  `PixelLayout`).
- Pull-based `StreamingDecode` is not implemented (`capabilities().streaming()`
  is `false` and returns typed `RowLevelDecode` unsupported); use sans-I/O
  `IncrementalDecode` or `push_decoder` for streaming decode.

## Status

**Imazen-Supported:** Tier 1 — Active Development · **API (Semver):** Evolving

`zenjxl-decoder` passes 40/40 [libjxl conformance](https://github.com/libjxl/conformance)
cases (Level 5 + Level 10) and 184/184 `codec-corpus` JXL files. `jxl-encoder`
is verified against three independent decoders (`jxl-rs`, `jxl-oxide`, `djxl`
v0.13.0).

### Production Supply Chain

Default builds (`#![forbid(unsafe_code)]`) depend only on pure-Rust crates:

- **Imazen / Zen crates:** [`zenjxl-decoder`](https://crates.io/crates/zenjxl-decoder), [`jxl-encoder`](https://crates.io/crates/jxl-encoder), [`zencodec`](https://crates.io/crates/zencodec), [`zenpixels`](https://crates.io/crates/zenpixels), [`enough`](https://crates.io/crates/enough), [`whereat`](https://crates.io/crates/whereat), plus transitive Imazen foundations (`archmage`, `magetypes`, `magemath`, `how-far`, `lcms`, `linear-srgb`, `garb`, `zenpixels-convert`).
- **Audited external utilities:** `bytemuck`, `rgb`, `thiserror` (plus optional `imgref`, `rayon`, `brotli` via feature flags).

## License & Support
**Imazen-Supported:** Tier 1 — Active Development · **API (Semver):** Evolving

Dual-licensed: [AGPL-3.0](https://github.com/imazen/zenjxl/blob/main/LICENSE-AGPL3) or [commercial](https://github.com/imazen/zenjxl/blob/main/LICENSE-COMMERCIAL).

I've maintained and developed open-source image server software -- and the 40+
library ecosystem it depends on -- full-time since 2011. Fifteen years of
continual maintenance, backwards compatibility, support, and the (very rare)
security patch. That kind of stability requires sustainable funding, and
dual-licensing is how we make it work without venture capital or rug-pulls.
Support sustainable and secure software; swap patch tuesday for patch leap-year.

[Our open-source products](https://www.imazen.io/open-source)

**Your options:**

- **Startup license** -- $1 if your company has under $1M revenue and fewer
  than 5 employees. [Get a key](https://www.imazen.io/pricing)
- **Commercial subscription** -- Governed by the Imazen Site-wide Subscription
  License v1.1 or later. Apache 2.0-like terms, no source-sharing requirement.
  Sliding scale by company size.
  [Pricing & 60-day free trial](https://www.imazen.io/pricing)
- **AGPL v3** -- Free and open. Share your source if you distribute.

See [LICENSE-COMMERCIAL](https://github.com/imazen/zenjxl/blob/main/LICENSE-COMMERCIAL) for details.

Upstream code from [libjxl/libjxl](https://github.com/libjxl/libjxl) is licensed under BSD-3-Clause.
Our additions and improvements are dual-licensed (AGPL-3.0 or commercial) as above.

### Upstream contribution

We are willing to release our improvements under the original BSD-3-Clause
license if upstream takes over maintenance of those improvements. We'd rather
contribute back than maintain a parallel codebase. Open an issue or reach out.

## Part of the Imazen Ecosystem

| | |
|:--|:--|
| **Codecs** ¹ | [zenjpeg] · [zenpng] · [zenwebp] · [zengif] · [zenavif] · **zenjxl** · [zenjxl-decoder] · [jxl-encoder] · [zenbitmaps] · [zentiff] |
| Internals & compression | [rav1d-safe] · [zenavif-parse] · [zenavif-serialize] · [zenav1-svt] · [zenflate] · [zenzstd] · [zenhash] |
| Processing & color | [zenresize] · [zenquant] · [zenblend] · [zenfilters] · [zensally] · [zentone] · [zenpixels] · [zenpixels-convert] · [linear-srgb] · [garb] · [zenyuv] · [lcms] |
| Pipeline, metrics & ML | [zenpipe] · [zencodec] · [zencodecs] · [zenlayout] · [zennode] · [zenwasm] · [zensim] · [zensim-regress] · [fast-ssim2] · [butteraugli] · [zenanalyze] · [zenpredict] · [zenpicker] · [zenanalyze-api] · [imazen-26] |
| Rust foundations | [archmage] · [magetypes] · [magemath] · [enough] · [how-far] · [how-far-really] · [whereat] · [zenbench] · [winarm-cpufeatures] · [cargo-copter] · [cargo-read] |
| Products & catalog | [Imageflow] ([.NET][imageflow-dotnet] · [Node][imageflow-node] · [Go][imageflow-go]) · [Imageflow Server] · [ImageResizer] (C#) · [All 80+ crates & support tiers](https://www.imazen.io/open-source) · [All Products Pack](https://www.imazen.io/pricing) |

<sub>¹ 100% safe, pure-Rust codecs</sub>

[Imazen Open Source](https://www.imazen.io/open-source) · [All Products Pack ($1+)](https://www.imazen.io/pricing) · [@imazen](https://github.com/imazen) · [@lilith](https://github.com/lilith) · [lib.rs/~lilith](https://lib.rs/~lilith)

[zenjpeg]: https://github.com/imazen/zenjpeg
[zenpng]: https://github.com/imazen/zenpng
[zenwebp]: https://github.com/imazen/zenwebp
[zengif]: https://github.com/imazen/zengif
[zenavif]: https://github.com/imazen/zenavif
[zenjxl-decoder]: https://github.com/imazen/zenjxl-decoder
[jxl-encoder]: https://github.com/imazen/jxl-encoder
[zenbitmaps]: https://github.com/imazen/zenbitmaps
[zentiff]: https://github.com/imazen/zenextras
[rav1d-safe]: https://github.com/imazen/rav1d-safe
[zenavif-parse]: https://github.com/imazen/zenavif
[zenavif-serialize]: https://github.com/imazen/zenavif
[zenav1-svt]: https://github.com/imazen/zenav1-svt
[zenflate]: https://github.com/imazen/zenflate
[zenzstd]: https://github.com/imazen/zenzstd
[zenhash]: https://github.com/imazen/zenhash
[zenresize]: https://github.com/imazen/zenresize
[zenquant]: https://github.com/imazen/zenquant
[zenblend]: https://github.com/imazen/zenblend
[zenfilters]: https://github.com/imazen/zenpipe
[zensally]: https://github.com/imazen/zensally
[zentone]: https://github.com/imazen/zentone
[zenpixels]: https://github.com/imazen/zenpixels
[zenpixels-convert]: https://github.com/imazen/zenpixels
[linear-srgb]: https://github.com/imazen/linear-srgb
[garb]: https://github.com/imazen/garb
[zenyuv]: https://github.com/imazen/zenjpeg
[lcms]: https://github.com/imazen/lcms
[zenpipe]: https://github.com/imazen/zenpipe
[zencodec]: https://github.com/imazen/zencodec
[zencodecs]: https://github.com/imazen/zenpipe
[zenlayout]: https://github.com/imazen/zenpipe
[zennode]: https://github.com/imazen/zennode
[zenwasm]: https://github.com/imazen/zenwasm
[zensim]: https://github.com/imazen/zensim
[zensim-regress]: https://github.com/imazen/zensim
[fast-ssim2]: https://github.com/imazen/fast-ssim2
[butteraugli]: https://github.com/imazen/butteraugli
[zenanalyze]: https://github.com/imazen/zenanalyze
[zenpredict]: https://github.com/imazen/zenanalyze
[zenpicker]: https://github.com/imazen/zenanalyze
[zenanalyze-api]: https://github.com/imazen/zenanalyze
[imazen-26]: https://github.com/imazen/imazen-26
[archmage]: https://github.com/imazen/archmage
[magetypes]: https://github.com/imazen/archmage
[magemath]: https://github.com/imazen/archmage
[enough]: https://github.com/imazen/enough
[how-far]: https://github.com/imazen/how-far
[how-far-really]: https://github.com/imazen/how-far
[whereat]: https://github.com/lilith/whereat
[zenbench]: https://github.com/imazen/zenbench
[winarm-cpufeatures]: https://github.com/imazen/winarm-cpufeatures
[cargo-copter]: https://github.com/imazen/cargo-copter
[cargo-read]: https://github.com/imazen/cargo-read
[Imageflow]: https://github.com/imazen/imageflow
[Imageflow Server]: https://github.com/imazen/imageflow-dotnet-server
[ImageResizer]: https://github.com/imazen/resizer
[imageflow-dotnet]: https://github.com/imazen/imageflow-dotnet
[imageflow-node]: https://github.com/imazen/imageflow-node
[imageflow-go]: https://github.com/imazen/imageflow-go
