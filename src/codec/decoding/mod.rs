use super::*;
use alloc::borrow::Cow;
use alloc::boxed::Box;
use alloc::vec::Vec;
use core::num::NonZeroU64;

use alloc::string::ToString;

use jxl::api::{
    JxlCodestreamLevel, JxlDecoder as NativeJxlDecoder, JxlDecoderOptions, JxlOutputBuffer,
    ProcessingResult, states as jxl_states,
};
use zencodec::decode::{
    AnimationFrame, BatchMeta, DecodeCapabilities, DecodeDetails, DecodeOutput, DecodePolicy,
    OutputInfo, OwnedAnimationFrame, RowMetadata, SinkError, StripDimensions, Unsupported,
};
use zencodec::errors::CategorizedError;
use zencodec::{ImageInfo, Orientation, OrientationHint, ResourceLimits, UnsupportedOperation};
use zenpixels::{ByteStorageMut, Cicp, PixelBuf};

use enough::Stop;

use crate::decode::{
    CmsProvider, CodestreamAdmission, DecodedHeaderMeta, HeaderAdmission, JxlInfo, JxlLimits,
    adopt_pixels, alloc_pixel_storage, clamp_f32_buf, clamp_f32_strided, configure_decoder_header,
    decode_frame_to_storage, decode_with_still_admission_and_cms, direct_output_buffer_compatible,
    finish_decoded_frame, hdr_metadata, map_err, probe, probe_output_with_cms,
    probe_output_with_cms_and_loops, read_decode_header, read_header_with_stop,
    still_output_orientation,
};

#[inline]
fn is_jxl_stop(err: &At<JxlError>) -> bool {
    matches!(err.error(), JxlError::Cancelled(_))
}

/// Determine the decoder `parallel` flag from limits.
pub(crate) fn policy_to_parallel(limits: &Option<ResourceLimits>) -> Option<bool> {
    limits.as_ref().map(|l| l.threading().is_parallel())
}

mod animation;
mod gainmap;
pub use animation::JxlAnimationFrameDecoder;
pub(crate) use gainmap::*;

static JXL_DECODE_CAPS: DecodeCapabilities = {
    let caps = DecodeCapabilities::new()
        .with_incremental(true)
        .with_icc(true)
        .with_cicp(true)
        .with_hdr(true)
        .with_exif(true)
        .with_xmp(true)
        .with_gain_map(true)
        .with_inventory(cfg!(feature = "inventory"))
        .with_native_gray(true)
        .with_native_16bit(true)
        .with_native_f32(true)
        .with_native_alpha(true)
        .with_animation(true)
        .with_cheap_probe(true)
        .with_enforces_max_pixels(true)
        .with_enforces_max_memory(true)
        .with_enforces_max_input_bytes(true)
        .with_stop(true)
        .with_threads_supported_range(
            1,
            if cfg!(feature = "threads") {
                u16::MAX
            } else {
                1
            },
        );
    #[cfg(feature = "reconstruct-hdr")]
    let caps = caps.with_reconstructs_hdr(true);
    caps
};

/// Supported pixel descriptors for decoding.
///
/// jxl-rs can decode to U8/U16/F32 × Gray/GrayAlpha/RGB/RGBA.
static JXL_DECODE_DESCRIPTORS: &[PixelFormat] = &[
    // 8-bit
    PixelFormat::RGB8_SRGB,
    PixelFormat::RGBA8_SRGB,
    PixelFormat::GRAY8_SRGB,
    PixelFormat::GRAYA8_SRGB,
    // 16-bit
    PixelFormat::RGB16_SRGB,
    PixelFormat::RGBA16_SRGB,
    PixelFormat::GRAY16_SRGB,
    zenpixels::PixelFormat::new_const(
        zenpixels::SampleLayout::new(
            zenpixels::SampleType::U16,
            zenpixels::ChannelOrder::GrayAlpha,
        ),
        GRAY_SRGB_ALPHA,
    ),
    // f32 linear
    PixelFormat::RGBF32_LINEAR,
    PixelFormat::RGBAF32_LINEAR,
    PixelFormat::GRAYF32_LINEAR,
    zenpixels::PixelFormat::new_const(
        zenpixels::SampleLayout::new(
            zenpixels::SampleType::F32,
            zenpixels::ChannelOrder::GrayAlpha,
        ),
        GRAY_LINEAR_ALPHA,
    ),
];

// ── JxlDecoderConfig ────────────────────────────────────────────────

/// JPEG XL decoder configuration.
///
/// Implements [`zencodec::decode::DecoderConfig`].
#[derive(Clone, Debug, Default)]
pub struct JxlDecoderConfig {
    max_still_codestream_level: JxlCodestreamLevel,
    animation_frame_headers: Option<NonZeroU64>,
    cms: CmsProvider,
}

impl JxlDecoderConfig {
    pub fn new() -> Self {
        Self::default()
    }

    /// Select the maximum codestream level for primary still probes and
    /// pixel decoding. The default is Level 5.
    ///
    /// Level 10 permits higher sample precision and wider Modular bounds.
    /// Still canvas and preview retain Level 5 axis, area and ICC bounds,
    /// and tighter request limits still apply. When a one-shot Level 10
    /// still decode carries a memory limit, the wrapper reserves its output
    /// buffer from the native decoder's allowance. Animation admission is
    /// configured separately. Recursive auxiliary codestreams retain Level 5.
    #[must_use]
    pub fn with_max_still_codestream_level(mut self, level: JxlCodestreamLevel) -> Self {
        self.max_still_codestream_level = level;
        self
    }

    /// Admit Level 10 animations with a finite native frame-header budget.
    ///
    /// This opts into Level 10 temporal rules. The budget counts completed
    /// frame-header parses per opened handle, including hidden frames and
    /// replays. It does not measure displayed frames or pixel work. Tighter
    /// limits still apply. Stills and recursive auxiliary codestreams keep
    /// their own admission policy.
    #[must_use]
    pub fn with_level10_animation(mut self, max_frame_headers: NonZeroU64) -> Self {
        self.animation_frame_headers = Some(max_frame_headers);
        self
    }

    /// Install a custom color-management provider (`JxlCms`) for ICC and
    /// CMYK transforms on coalesced decode operations.
    ///
    /// By default (with the `cms` feature enabled), pure-Rust Little CMS
    /// ([`crate::Lcms`]) is installed.
    #[must_use]
    pub fn with_cms<C: jxl::api::JxlCms + Sync + 'static>(mut self, cms: C) -> Self {
        self.cms = CmsProvider::Custom(Arc::new(cms));
        self
    }

    /// Disable color-management transforms (ICC / CMYK CMS stage).
    ///
    /// Standard sRGB / P3 / BT.2020 / grayscale images without CMS
    /// conversion remain unaffected.
    #[must_use]
    pub fn without_cms(mut self) -> Self {
        self.cms = CmsProvider::Disabled;
        self
    }

    /// Fail-fast validation of the configured decoder parameters.
    ///
    /// Both selectable conformance levels are valid decoder settings.
    /// The method exists so callers can write the same
    /// `cfg.validate()?` pattern across encoder and decoder configs in
    /// generic batch code.
    pub fn validate(&self) -> Result<(), crate::ValidationError> {
        Ok(())
    }
}

impl zencodec::decode::DecoderConfig for JxlDecoderConfig {
    // Envelope (Pattern B) — see the `EncoderConfig` impl. No fallible
    // methods here; the bridge carries `JxlError` at the `DecodeJob`
    // boundaries.
    type Error = At<zencodec::CodecError>;
    type Job<'a> = JxlDecodeJob;

    fn formats() -> &'static [ImageFormat] {
        &[ImageFormat::Jxl]
    }

    fn supported_pixel_formats() -> &'static [PixelFormat] {
        JXL_DECODE_DESCRIPTORS
    }

    fn capabilities() -> &'static DecodeCapabilities {
        &JXL_DECODE_CAPS
    }

    fn estimate_decode_resources(
        &self,
        image: &zencodec::estimate::ImageCharacteristics,
        compute: &zencodec::estimate::ComputeEnvironment,
    ) -> zencodec::estimate::ResourceEstimate {
        use zencodec::estimate::{ResourceEstimate, ThreadingInformation};
        // jxl-encoder ships a calibrated *encode* heuristic; the
        // zenjxl-decoder dependency exposes no decode estimate, so model
        // it here (output buffer + VarDCT/modular working set + fixed
        // overhead). Reported SERIAL: jxl-rs can thread, but the wrapper
        // does not characterize a scaling knee, so the estimate does not
        // promise core scaling.
        let out_bpp = image.pixel_format().layout().bytes_per_pixel() as u8;
        let (peak_est, peak_max, wall_ms) =
            estimate_jxl_decode(image.width(), image.height(), out_bpp);
        ResourceEstimate::new(peak_est, wall_ms)
            .with_peak_memory_bytes_max(peak_max)
            .with_threading(ThreadingInformation::SERIAL)
            .at_cores(compute.cores())
    }

    fn job<'a>(self) -> Self::Job<'a> {
        JxlDecodeJob {
            limits: None,
            policy: DecodePolicy::none(),
            pulse: None,
            max_still_codestream_level: self.max_still_codestream_level,
            animation_frame_headers: self.animation_frame_headers,
            start_frame_index: 0,
            extract_gain_map: false,
            gain_map_render: zencodec::gainmap::GainMapRender::default(),
            orientation: OrientationHint::Preserve,
            cms: self.cms,
        }
    }
}

/// Estimate `(peak_memory_bytes_est, peak_memory_bytes_max, wall_ms)` for a JXL
/// decode of a `width × height` image producing `out_bpp` bytes per output pixel.
///
/// Uses saturating arithmetic so forged/extreme dimensions saturate at
/// `u64::MAX` instead of wrapping or panicking.
///
/// Model (a rough envelope, not a measured calibration — JXL decode peak
/// is content-dependent on the VarDCT vs modular path):
/// * **peak_est** = output buffer (`W·H·out_bpp`) + a VarDCT/modular working
///   set + a fixed entropy/context overhead. The working set is taken as
///   `WORKING_BYTES_PER_PX` per pixel — the decoder carries the image as
///   internal f32 planes (≈ 3·4 B/px for XYB/RGB) plus LF/HF coefficient
///   and upsampling buffers, the largest live set across the passes.
/// * **peak_max** = `peak_est` + up to 4 retained reference frames (`64 B/px` =
///   4 frames × 4 f32 planes for patches and blending).
/// * **wall_ms** = pixels / throughput, at a conservative
///   `DECODE_MPIX_PER_S` (JXL decode is markedly slower per pixel than
///   PNG/JPEG).
#[must_use]
fn estimate_jxl_decode(width: u32, height: u32, out_bpp: u8) -> (u64, u64, u64) {
    // Internal working set beyond the output buffer: f32 color planes plus
    // coefficient / upsampling scratch — the dominant live allocation on
    // the VarDCT path.
    const WORKING_BYTES_PER_PX: u64 = 24;
    // Patches and blending can retain up to four native reference frames,
    // each holding up to three f32 color planes and one f32 alpha plane.
    const REFERENCE_FRAMES_BYTES_PER_PX: u64 = 4 * 4 * 4;
    // Entropy tables, context model, frame header scratch — size-independent.
    const FIXED_OVERHEAD_BYTES: u64 = 16 * 1024 * 1024;
    // Conservative JXL decode throughput (megapixels / second).
    const DECODE_MPIX_PER_S: f64 = 60.0;

    let pixels = u64::from(width).saturating_mul(u64::from(height));
    let output_bytes = pixels.saturating_mul(u64::from(out_bpp));
    let working = pixels.saturating_mul(WORKING_BYTES_PER_PX);
    let peak_est = output_bytes
        .saturating_add(working)
        .saturating_add(FIXED_OVERHEAD_BYTES);
    let frame_floor = pixels.saturating_mul(u64::from(out_bpp).max(4));
    let reference_frames = pixels.saturating_mul(REFERENCE_FRAMES_BYTES_PER_PX);
    let peak_max = peak_est.max(frame_floor).saturating_add(reference_frames);
    let wall_ms = (pixels as f64 / (DECODE_MPIX_PER_S * 1_000.0)).ceil() as u64;
    (peak_est, peak_max, wall_ms)
}

// ── JxlDecodeJob ────────────────────────────────────────────────────

/// Per-operation decode job for JPEG XL.
pub struct JxlDecodeJob {
    pub(crate) limits: Option<ResourceLimits>,
    pub(crate) policy: DecodePolicy,
    pub(crate) pulse: Option<zencodec::SharedPulse>,
    pub(crate) max_still_codestream_level: JxlCodestreamLevel,
    pub(crate) animation_frame_headers: Option<NonZeroU64>,
    pub(crate) start_frame_index: u32,
    pub(crate) extract_gain_map: bool,
    /// Gain-map rendition intent. `Components` (and `ReconstructHdr` when
    /// `reconstruct-hdr` is off) decodes the `jhgm` gain-map codestream
    /// into a [`zencodec::decode::DecodedGainMap`]. Default `BaseOnly`.
    pub(crate) gain_map_render: zencodec::gainmap::GainMapRender,
    /// How to handle the image's stored EXIF/container orientation.
    ///
    /// Default [`OrientationHint::Preserve`] — the zencodec ecosystem
    /// default. Under `Preserve` the JXL decoder does **not** bake the
    /// orientation: pixels are emitted in their stored orientation and
    /// [`ImageInfo`] reports the coded dimensions plus the intrinsic EXIF
    /// [`Orientation`]. Under [`Correct`](OrientationHint::Correct) the
    /// decoder bakes the stored orientation natively (display dims,
    /// `Identity` residual). [`CorrectAndTransform`] and
    /// [`ExactTransform`] additionally apply the requested transform on top
    /// of the decoder's native bake.
    ///
    /// [`CorrectAndTransform`]: OrientationHint::CorrectAndTransform
    /// [`ExactTransform`]: OrientationHint::ExactTransform
    pub(crate) orientation: OrientationHint,
    pub(crate) cms: CmsProvider,
}

impl JxlDecodeJob {
    /// Enable extraction of the HDR gain map (ISO 21496-1 `jhgm` box).
    ///
    /// When `true`, a [`GainMapSource`](zencodec::gainmap::GainMapSource) is
    /// attached to the [`DecodeOutput`](zencodec::decode::DecodeOutput) as a
    /// typed extension (retrievable via `extras::<GainMapSource>()`).
    /// The source contains the raw JXL codestream and parsed ISO 21496-1
    /// metadata, ready for downstream decode.
    ///
    /// Defaults to `false` — gain map data is skipped even when present.
    /// [`GainMapPresence`](zencodec::gainmap::GainMapPresence) on [`ImageInfo`] is
    /// populated on full and incremental decodes (`Unknown` on header-only
    /// container probes where trailing `jhgm` boxes have not been parsed).
    pub fn with_extract_gain_map(mut self, extract: bool) -> Self {
        self.extract_gain_map = extract;
        self
    }

    /// Gain-map rendition intent for jhgm bundles.
    ///
    /// With the `reconstruct-hdr` feature (`reconstructs_hdr()` is
    /// `true`), `ReconstructHdr` applies natively: an SDR-base bundle
    /// gets the gain map applied via `zenpixels-convert` (`gainmap`
    /// feature) into linear f32/f16 RGBA with a content-light-level /
    /// mastering-display envelope; an
    /// HDR-base bundle (JXL-typical) returns the base, which already
    /// carries its own HDR signaling. Without the feature,
    /// `ReconstructHdr` downgrades to surfacing
    /// [`zencodec::gainmap::GainMapRender::Components`] — the base stays honestly
    /// labeled and the caller applies one layer up.
    pub fn with_gain_map_render(mut self, render: zencodec::gainmap::GainMapRender) -> Self {
        self.gain_map_render = render;
        self
    }

    /// Build a concrete native incremental (sans-I/O) JPEG XL decoder
    /// without [`zencodec::decode::FusedIncrementalDecoder`] erasure.
    #[must_use]
    pub fn incremental_decoder(self, preferred: &[PixelFormat]) -> crate::JxlIncrementalDecoder {
        crate::JxlIncrementalDecoder::new(self, preferred)
    }

    /// Strip metadata fields from an `ImageInfo` according to the decode policy.
    pub(crate) fn apply_policy(info: ImageInfo, policy: &DecodePolicy) -> ImageInfo {
        let mut info = info;
        if !policy.resolve_icc(true) {
            info.source_color.icc_profile = None;
        }
        if !policy.resolve_exif(true) {
            info.embedded_metadata.exif = None;
        }
        if !policy.resolve_xmp(true) {
            info.embedded_metadata.xmp = None;
        }
        info
    }

    /// Convert native JxlInfo into zencodec ImageInfo.
    pub(crate) fn jxl_info_to_image_info(info: &JxlInfo) -> ImageInfo {
        let mut image_info = ImageInfo::new(info.width, info.height, ImageFormat::Jxl)
            .with_alpha(info.has_alpha)
            .with_bit_depth(info.bit_depth.unwrap_or(8))
            .with_channel_count(match (info.is_gray, info.has_alpha) {
                (true, false) => 1,
                (true, true) => 2,
                (false, false) => 3,
                (false, true) => 4,
            });

        if info.has_animation {
            image_info = image_info.with_sequence(zencodec::ImageSequence::Animation {
                frame_count: None,
                loop_count: None,
                random_access: false,
            });
        }

        // `info.orientation` is the *residual* EXIF orientation of the
        // emitted pixels (mode-aware): Identity when the JXL decoder baked
        // the stored orientation (Correct path, `adjust_orientation = true`),
        // and the intrinsic stored orientation when it did not (Preserve
        // path). Reporting the residual — not the intrinsic tag — is what
        // avoids the double-rotation hazard: paired with `info.width`/
        // `info.height` (also the emitted geometry), a consumer that applies
        // the reported orientation lands upright exactly once. The extra
        // transform of `CorrectAndTransform`/`ExactTransform` is applied (and
        // the report rewritten to Identity) by `apply_orientation_to_output`
        // / `report_probe_for_hint` after this base conversion.
        image_info = image_info
            .with_orientation(Orientation::from_exif(info.orientation).unwrap_or_default());

        if let Some((cp, tc, mc, fr)) = info.cicp {
            image_info = image_info
                .with_cicp(Cicp::new(cp, tc, mc, fr))
                .with_color_authority(zencodec::decode::ColorAuthority::Cicp);
        }

        if let Some(ref icc) = info.icc_profile {
            image_info = image_info.with_icc_profile(icc.clone());
        }

        if let Some(ref exif) = info.exif {
            image_info = image_info.with_exif(exif.clone());
        }

        if let Some(ref xmp) = info.xmp {
            image_info = image_info.with_xmp(xmp.clone());
        }

        image_info.source_color.content_light_level = info.hdr.content_light_level;
        image_info.source_color.mastering_display = info.hdr.mastering;

        image_info
    }

    /// Convert ResourceLimits to native JxlLimits.
    pub(crate) fn to_native_limits(limits: &Option<ResourceLimits>) -> Option<JxlLimits> {
        limits.as_ref().map(|l| JxlLimits {
            max_pixels: l.max_pixels,
            max_memory_bytes: l.max_memory_bytes,
        })
    }

    fn probe_primary(&self, data: &[u8]) -> Result<(JxlInfo, PixelFormat), At<JxlError>> {
        let admission = HeaderAdmission {
            mode: CodestreamAdmission::Still(self.max_still_codestream_level),
            limits: self.limits.as_ref(),
            orientation: self.orientation,
        };
        let stop = self
            .pulse
            .clone()
            .map(|pulse| Arc::new(pulse) as Arc<dyn Stop>);
        probe_output_with_cms(
            data,
            Self::decoder_adjust_orientation(self.orientation),
            Some(admission),
            stop,
            &self.cms,
        )
    }
}

// ── Orientation handling ─────────────────────────────────────────────
//
// The JXL decoder can bake the image's *intrinsic* (stored) orientation
// natively via `JxlDecoderOptions::adjust_orientation`. The zencodec
// `OrientationHint` is richer — it can also request an arbitrary extra
// transform on top — so we split each hint into two parts:
//
//   1. the decoder's `adjust_orientation` flag (does the decoder bake the
//      intrinsic orientation, or emit stored pixels?), and
//   2. an *extra* post-decode [`Orientation`] applied to the decoder's
//      output (Identity for the common cases; a real transform only for
//      `ExactTransform`/`CorrectAndTransform`).
//
// This leans on the decoder's native bake for `Correct` (the common case)
// — no pixel copy at all — and only falls back to an explicit buffer
// transform when the caller asks for a transform the codestream can't
// express on its own.
impl JxlDecodeJob {
    /// Whether `hint` bakes the pixels at all (transform → report `Identity`)
    /// vs. leaves them in their stored orientation (`Preserve`).
    ///
    /// This is the local equivalent of `OrientationHint::bakes()` — inlined so
    /// the adapter does not require an unreleased zencodec (published 0.1.21
    /// lacks `bakes()`; it is committed for 0.1.22 at `6136ff6`). [`Preserve`]
    /// is the only hint that leaves pixels untouched; every other hint bakes.
    ///
    /// Unlike codecs that bake every transform themselves, zenjxl splits the
    /// work: the JXL decoder bakes the intrinsic orientation natively
    /// ([`decoder_adjust_orientation`](Self::decoder_adjust_orientation)) and we
    /// apply only the residual transform
    /// ([`extra_orientation`](Self::extra_orientation)). So those two precise
    /// predicates — not this coarse one — drive the decode path; `hint_bakes` is
    /// kept as the single source of truth for "is this the preserve path?"
    /// (used in debug assertions and as the documented gate).
    ///
    /// [`Preserve`]: OrientationHint::Preserve
    fn hint_bakes(hint: OrientationHint) -> bool {
        !matches!(hint, OrientationHint::Preserve)
    }

    /// The `adjust_orientation` flag to pass to the JXL decoder for `hint`.
    ///
    /// `true` makes the decoder bake the stored orientation natively (so for
    /// [`Correct`](OrientationHint::Correct) and
    /// [`CorrectAndTransform`](OrientationHint::CorrectAndTransform) the pixels
    /// come back already EXIF-corrected). `false` emits stored pixels
    /// untransformed — used by [`Preserve`](OrientationHint::Preserve) and by
    /// [`ExactTransform`](OrientationHint::ExactTransform), which ignores EXIF
    /// and applies its literal transform to the raw stored pixels.
    ///
    /// Invariant: on the preserve path ([`hint_bakes`](Self::hint_bakes) is
    /// `false`) the result is always `false` and
    /// [`extra_orientation`](Self::extra_orientation) is `Identity` — i.e. the
    /// pixels are emitted exactly as stored.
    pub(crate) fn decoder_adjust_orientation(hint: OrientationHint) -> bool {
        match hint {
            OrientationHint::Preserve => false,
            OrientationHint::Correct => true,
            OrientationHint::CorrectAndTransform(_) => true,
            OrientationHint::ExactTransform(_) => false,
            // `OrientationHint` is `#[non_exhaustive]`; a future variant is
            // treated as preserve (no native bake) — the extra-transform
            // resolver below also returns Identity for it, so the net effect is
            // "leave pixels stored", the safest default.
            _ => false,
        }
    }

    /// The extra [`Orientation`] to apply to the decoder's output for `hint`,
    /// on top of whatever the decoder did natively (per
    /// [`decoder_adjust_orientation`]).
    ///
    /// - [`Preserve`](OrientationHint::Preserve): nothing extra (decoder emitted
    ///   stored pixels; we surface them as-is) → [`Identity`](Orientation::Identity).
    /// - [`Correct`](OrientationHint::Correct): the decoder already baked the
    ///   intrinsic orientation → [`Identity`](Orientation::Identity).
    /// - [`CorrectAndTransform(t)`](OrientationHint::CorrectAndTransform): the
    ///   decoder baked the intrinsic correction; apply `t` on top.
    /// - [`ExactTransform(t)`](OrientationHint::ExactTransform): the decoder
    ///   emitted stored pixels (EXIF ignored); apply `t` literally.
    pub(crate) fn extra_orientation(hint: OrientationHint) -> Orientation {
        match hint {
            OrientationHint::Preserve | OrientationHint::Correct => Orientation::Identity,
            OrientationHint::CorrectAndTransform(t) | OrientationHint::ExactTransform(t) => t,
            // Future `#[non_exhaustive]` variant: no extra transform.
            _ => Orientation::Identity,
        }
    }

    /// Rewrite a probe [`ImageInfo`] so it agrees with what `decode` will emit
    /// for `hint`.
    ///
    /// The base `info` comes from a probe whose `adjust_orientation` already
    /// matched [`decoder_adjust_orientation`], so its dims + reported
    /// orientation are correct for the decoder-native part:
    ///
    /// - On the **preserve path** ([`hint_bakes`](Self::hint_bakes) is `false`)
    ///   the info is returned untouched — stored dims + the intrinsic tag the
    ///   caller must still apply.
    /// - On a **bake path** the pixels are declared final, so the reported
    ///   orientation becomes [`Identity`](Orientation::Identity) (even when the
    ///   net transform is Identity, e.g. `ExactTransform(Identity)` or `Correct`
    ///   on an upright image — a consumer must never re-apply a stale tag). The
    ///   *extra* transform's axis-swap is folded into the reported dims.
    pub(crate) fn report_probe_for_hint(mut info: ImageInfo, hint: OrientationHint) -> ImageInfo {
        if !Self::hint_bakes(hint) {
            return info;
        }
        let extra = Self::extra_orientation(hint);
        let (ow, oh) = extra.output_dimensions(info.width, info.height);
        info.width = ow;
        info.height = oh;
        info.with_orientation(Orientation::Identity)
    }

    /// Apply the extra orientation transform for `hint` to a decoded pixel
    /// buffer + its [`ImageInfo`], rewriting the reported geometry + orientation
    /// to match what the caller asked for.
    ///
    /// The decoder already handled the intrinsic-orientation bake (per
    /// [`decoder_adjust_orientation`]); this applies only the residual transform
    /// of `ExactTransform`/`CorrectAndTransform`:
    ///
    /// - On the **preserve path** the inputs are returned untouched (stored
    ///   pixels, intrinsic tag).
    /// - On a **bake path** the reported orientation becomes
    ///   [`Identity`](Orientation::Identity) (the pixels are final). The pixel
    ///   *copy* is performed only when the extra transform is non-Identity; when
    ///   it is Identity (e.g. `Correct`, or `ExactTransform(Identity)`) the
    ///   buffer is kept as-is and only the tag is normalized to Identity.
    ///
    /// Operating on `(PixelBuf, ImageInfo)` rather than a built
    /// [`DecodeOutput`] keeps the source-encoding details and any gain-map
    /// extensions intact — those are reattached by the caller after this
    /// transform.
    pub(crate) fn apply_orientation_to_pixels(
        pixels: PixelBuf,
        mut info: ImageInfo,
        hint: OrientationHint,
    ) -> Result<(PixelBuf, ImageInfo), At<JxlError>> {
        if !Self::hint_bakes(hint) {
            // Preserve: stored pixels, intrinsic tag — leave both untouched.
            return Ok((pixels, info));
        }
        let extra = Self::extra_orientation(hint);
        if extra.is_identity() {
            // Bake path with no net transform (Correct, or
            // ExactTransform(Identity)): the decoder already produced the final
            // pixels; just declare them final so no stale tag is re-applied.
            info = info.with_orientation(Orientation::Identity);
            return Ok((pixels, info));
        }
        // Pixel-exact orientation transform — no resampling, no rounding.
        let baked = zenpixels_convert::orient::apply_orientation(&pixels.as_view(), extra)
            .map_err(|error| {
                if matches!(
                    error.error(),
                    zenpixels_convert::ConvertError::AllocationFailed
                ) {
                    whereat::at!(JxlError::OutOfMemory(error.to_string()))
                } else {
                    whereat::at!(JxlError::InvalidInput(error.to_string()))
                }
            })?;
        // `ImageInfo` has no dimension setter; the fields are public. Report the
        // baked buffer's geometry + Identity (pixels are now final, so no
        // consumer can double-apply a stale tag).
        info.width = baked.width();
        info.height = baked.height();
        info = info.with_orientation(Orientation::Identity);
        Ok((baked, info))
    }
}

impl<'a> zencodec::decode::DecodeJob<'a> for JxlDecodeJob {
    type Error = At<zencodec::CodecError>;
    type Dec = JxlDecoder<'a>;
    type StreamDec = Unsupported<At<zencodec::CodecError>>;
    type AnimationFrameDec = JxlAnimationFrameDecoder;

    fn with_pulse(mut self, pulse: zencodec::SharedPulse) -> Self {
        self.pulse = Some(pulse);
        self
    }

    fn with_limits(mut self, limits: ResourceLimits) -> Self {
        self.limits = Some(limits);
        self
    }

    fn with_start_frame_index(mut self, index: u32) -> Self {
        self.start_frame_index = index;
        self
    }

    fn with_gain_map_render(self, render: zencodec::gainmap::GainMapRender) -> Self {
        // Delegate to the inherent builder (also reachable without the
        // trait import); keeps the dyn `set_gain_map_render` parity path
        // working instead of falling through to the provided no-op.
        JxlDecodeJob::with_gain_map_render(self, render)
    }

    fn try_set_policy(&mut self, policy: DecodePolicy) -> Result<(), UnsupportedOperation> {
        let mut admitted = DecodePolicy::none();
        admitted.allow_icc = policy.allow_icc;
        admitted.allow_exif = policy.allow_exif;
        admitted.allow_xmp = policy.allow_xmp;
        admitted.allow_progressive = policy.allow_progressive;
        admitted.allow_animation = policy.allow_animation;
        if policy.allow_truncated == Some(false) {
            admitted.allow_truncated = Some(false);
        }
        // `strict`, `allow_truncated: Some(true)`, and any future fields are not enforced.
        if admitted != policy {
            return Err(UnsupportedOperation::DecodePolicy);
        }
        self.policy = policy;
        Ok(())
    }

    fn with_orientation(mut self, hint: OrientationHint) -> Self {
        self.orientation = hint;
        self
    }

    /// Container-level structural inventory (see `docs/INVENTORY.md`).
    ///
    /// Dispositions describe this job's one-shot `Decode` path: Exif/XMP
    /// follow the decode policy, `jhgm` follows the gain-map settings.
    #[cfg(feature = "inventory")]
    fn inventory(
        &self,
        data: &[u8],
    ) -> Result<zencodec::inventory::Inventory, At<zencodec::CodecError>> {
        (move || -> Result<zencodec::inventory::Inventory, At<zencodec::CodecError>> {
            if let Some(ref limits) = self.limits {
                limits.check_input_size(data.len() as u64).map_err(|e| {
                    zencodec::CodecError::of(whereat::at!(JxlError::LimitExceeded(
                        e.to_string(),
                        e.kind()
                    )))
                })?;
            }
            let cfg = crate::inventory::WalkConfig {
                exif: self.policy.resolve_exif(true),
                xmp: self.policy.resolve_xmp(true),
                gain_map: match self.gain_map_render {
                    zencodec::gainmap::GainMapRender::BaseOnly if !self.extract_gain_map => {
                        crate::inventory::GainMapMode::Off
                    }
                    zencodec::gainmap::GainMapRender::BaseOnly => {
                        crate::inventory::GainMapMode::Surface
                    }
                    #[cfg(feature = "reconstruct-hdr")]
                    zencodec::gainmap::GainMapRender::ReconstructHdr { .. } => {
                        crate::inventory::GainMapMode::Reconstruct
                    }
                    _ => crate::inventory::GainMapMode::Components,
                },
                max_memory: self.limits.as_ref().and_then(|l| l.max_memory_bytes),
            };
            let stop = self.pulse.as_ref().map(|p| p as &dyn Stop);
            crate::inventory::walk(data, cfg, stop).map_err(|e| match e {
                crate::inventory::WalkError::Parts(e) => {
                    use zencodec::errors::CategorizedError;
                    whereat::at!(zencodec::CodecError::from_parts(
                        Some("zenjxl"),
                        e.category(),
                        alloc::boxed::Box::new(e)
                    ))
                }
                crate::inventory::WalkError::Stopped(r) => {
                    zencodec::CodecError::of(whereat::at!(JxlError::Cancelled(r)))
                }
                crate::inventory::WalkError::Limit(m) => zencodec::CodecError::of(whereat::at!(
                    JxlError::LimitExceeded(m, zencodec::errors::LimitKind::Memory)
                )),
            })
        })()
    }

    fn probe(&self, data: &[u8]) -> Result<ImageInfo, At<zencodec::CodecError>> {
        (move || -> Result<ImageInfo, At<JxlError>> {
            // Probe in the same orientation mode the decode will use, so the
            // reported dims + orientation match what `decode` emits.
            let (info, _) = self.probe_primary(data)?;
            let image_info = Self::jxl_info_to_image_info(&info).with_source_encoding_details(info);
            // Fold in the extra transform's dims/Identity for the bake hints
            // that the decoder can't express natively.
            let image_info = Self::report_probe_for_hint(image_info, self.orientation);
            Ok(Self::apply_policy(image_info, &self.policy))
        })()
        .map_err(zencodec::CodecError::of)
    }

    fn output_info(&self, data: &[u8]) -> Result<OutputInfo, At<zencodec::CodecError>> {
        (move || -> Result<OutputInfo, At<JxlError>> {
            // Probe in the chosen orientation mode so `info` carries the emitted
            // (decoder-native) geometry; the extra transform is folded in below.
            let (info, native_desc) = self.probe_primary(data)?;
            // Final emitted geometry = decoder-native geometry with the extra
            // transform's axis-swap folded in.
            let extra = Self::extra_orientation(self.orientation);
            let (ow, oh) = extra.output_dimensions(info.width, info.height);
            // Total orientation the pipeline applies to the *stored* pixels —
            // the decoder's native bake (intrinsic on the bake path, Identity on
            // preserve) composed with the extra transform. Reported so the
            // framework's "remaining for caller" arithmetic stays correct.
            let applied = still_output_orientation(self.orientation, info.intrinsic_orientation);
            Ok(OutputInfo::full_decode(ow, oh, native_desc)
                .with_alpha(info.has_alpha)
                .with_orientation_applied(applied))
        })()
        .map_err(zencodec::CodecError::of)
    }

    fn decoder(
        self,
        data: Cow<'a, [u8]>,
        preferred: &[PixelFormat],
    ) -> Result<JxlDecoder<'a>, At<zencodec::CodecError>> {
        (move || -> Result<JxlDecoder<'a>, At<JxlError>> {
            // Enforce input size limit before decoding.
            if let Some(ref limits) = self.limits {
                limits
                    .check_input_size(data.len() as u64)
                    .map_err(|e| whereat::at!(JxlError::LimitExceeded(e.to_string(), e.kind())))?;
            }
            Ok(JxlDecoder {
                data,
                limits: self.limits,
                policy: self.policy,
                pulse: self.pulse,
                max_still_codestream_level: self.max_still_codestream_level,
                preferred: preferred.to_vec(),
                extract_gain_map: self.extract_gain_map,
                gain_map_render: self.gain_map_render,
                orientation: self.orientation,
                cms: self.cms,
            })
        })()
        .map_err(zencodec::CodecError::of)
    }

    fn streaming_decoder(
        self,
        _data: Cow<'a, [u8]>,
        _preferred: &[PixelFormat],
    ) -> Result<Unsupported<At<zencodec::CodecError>>, At<zencodec::CodecError>> {
        Err(JxlError::from(UnsupportedOperation::RowLevelDecode).into())
    }

    fn wrap_sink_error(err: SinkError) -> At<zencodec::CodecError> {
        JxlError::Sink(err).into()
    }

    fn push_decoder(
        self,
        data: Cow<'a, [u8]>,
        sink: &mut dyn zencodec::decode::DecodeRowSink,
        preferred: &[PixelFormat],
    ) -> Result<OutputInfo, At<zencodec::CodecError>> {
        (move || -> Result<OutputInfo, At<JxlError>> {
            if let Some(ref limits) = self.limits {
                limits
                    .check_input_size(data.len() as u64)
                    .map_err(|e| whereat::at!(JxlError::LimitExceeded(e.to_string(), e.kind())))?;
            }
            let extra = Self::extra_orientation(self.orientation);
            let reconstruct_in_stored_order = cfg!(feature = "reconstruct-hdr")
                && matches!(
                    self.gain_map_render,
                    zencodec::gainmap::GainMapRender::ReconstructHdr { .. }
                );

            // Direct-write fast path: single header parse, decode straight
            // into compatible caller-owned single-slab sink storage without
            // allocating or copying an intermediate raster.
            if sink.prefers_direct_write() && extra.is_identity() && !reconstruct_in_stored_order {
                let native_limits = Self::to_native_limits(&self.limits);
                let parallel = policy_to_parallel(&self.limits);
                let alloc_pref = self
                    .limits
                    .as_ref()
                    .map(|l| l.prefer_fallible_allocations)
                    .unwrap_or_default();
                let report_pulse = self
                    .pulse
                    .as_ref()
                    .map(|p| p as &dyn zencodec::Pulse)
                    .filter(|p| zencodec::how_far::Report::may_report(*p));
                // When reporting via staged Pulse phases, pass the active
                // stage handle as the per-call stop/pulse rather than also
                // installing `options.stop`, avoiding double-polling.
                let stop_arc: Option<Arc<dyn Stop>> = if report_pulse.is_some() {
                    None
                } else {
                    self.pulse.clone().map(|p| Arc::new(p) as Arc<dyn Stop>)
                };
                let reject_progressive = !self.policy.resolve_progressive(true);
                let adjust_orientation = Self::decoder_adjust_orientation(self.orientation);
                let admission = HeaderAdmission {
                    mode: CodestreamAdmission::Still(self.max_still_codestream_level),
                    limits: self.limits.as_ref(),
                    orientation: self.orientation,
                };
                let cms = self.cms.clone();
                let make_options = || {
                    let mut options = JxlDecoderOptions::default()
                        .with_adjust_orientation(adjust_orientation)
                        .with_reject_progressive(reject_progressive);
                    cms.apply(&mut options);
                    if let Some(p) = parallel {
                        options = options.with_parallel(p);
                    }
                    if let Some(stop) = &stop_arc {
                        options = options.with_stop(stop.clone());
                    }
                    options
                };
                let mut input: &[u8] = &data;
                let decode_direct =
                    |decoder: jxl::api::JxlDecoder<jxl::api::states::WithImageInfo>,
                     input: &mut &[u8],
                     meta: &crate::decode::DecodedHeaderMeta,
                     sink: &mut dyn zencodec::decode::DecodeRowSink,
                     decode_pulse: Option<&dyn zencodec::Pulse>|
                     -> Result<
                        jxl::api::JxlDecoder<jxl::api::states::WithImageInfo>,
                        At<JxlError>,
                    > {
                        let decoder = match match decode_pulse {
                            Some(p) => decoder.process_with_pulse(input, p),
                            None => decoder.process(input),
                        }
                        .map_err(|e| e.map_error(map_err))?
                        {
                            ProcessingResult::Complete { result } => result,
                            ProcessingResult::NeedsMoreInput { .. } => {
                                return Err(whereat::at!(JxlError::UnexpectedEof(
                                    "JXL: insufficient data for frame".into(),
                                )));
                            }
                        };
                        if let Some(p) = decode_pulse {
                            let (units, is_last) = decoder.frame_work_units();
                            let total = if is_last {
                                zencodec::how_far::Total::Exact(units)
                            } else {
                                zencodec::how_far::Total::Estimated(units)
                            };
                            let _ = p.set_total(total);
                        }
                        let hdr = hdr_metadata(&data, meta.intensity_target);
                        let mut row_meta = RowMetadata::default();
                        if meta.origin != zenpixels::ColorOrigin::assumed() {
                            row_meta.origin = Some(meta.origin.clone());
                        }
                        row_meta.hdr = hdr.clone();

                        sink.begin(meta.width, meta.height, meta.spec.clone())
                            .map_err(|e| whereat::at!(JxlError::Sink(e)))?;

                        if sink.max_buffer_rows().get() >= meta.height {
                            let mut view = sink
                                .provide_buffer_with_metadata(
                                    BatchMeta::final_rows(0),
                                    StripDimensions::new(meta.width, meta.height),
                                    &meta.spec,
                                    &row_meta,
                                )
                                .map_err(|e| whereat::at!(JxlError::Sink(e)))?;
                            if view.width() != meta.width
                                || view.height() != meta.height
                                || view.format() != &meta.spec
                            {
                                return Err(whereat::at!(JxlError::Sink(
                                "sink returned a buffer with a different geometry or descriptor"
                                    .into(),
                            )));
                            }
                            if let Some((slab, stride)) = view.as_strided_mut()
                                && direct_output_buffer_compatible(
                                    slab,
                                    stride,
                                    meta.height as usize,
                                    meta.bytes_per_row,
                                    meta.chosen.channel_type,
                                )
                            {
                                let output = JxlOutputBuffer::new_with_stride(
                                    slab,
                                    meta.height as usize,
                                    meta.bytes_per_row,
                                    stride,
                                );
                                let done = match match decode_pulse {
                                    Some(p) => decoder.process_with_pulse(input, &mut [output], p),
                                    None => decoder.process(input, &mut [output]),
                                }
                                .map_err(|e| e.map_error(map_err))?
                                {
                                    ProcessingResult::Complete { result } => result,
                                    ProcessingResult::NeedsMoreInput { .. } => {
                                        return Err(whereat::at!(JxlError::UnexpectedEof(
                                            "JXL: insufficient data for pixels".into(),
                                        )));
                                    }
                                };
                                if meta.should_clamp_f32(&hdr) {
                                    clamp_f32_strided(
                                        slab,
                                        meta.height as usize,
                                        meta.bytes_per_row,
                                        stride,
                                    );
                                }
                                Ok(done)
                            } else {
                                let mut buf = alloc_pixel_storage(
                                    meta.chosen.channel_type,
                                    alloc_pref,
                                    meta.buf_size,
                                )?;
                                let output = JxlOutputBuffer::new(
                                    buf.as_bytes_mut(),
                                    meta.height as usize,
                                    meta.bytes_per_row,
                                );
                                let done = match match decode_pulse {
                                    Some(p) => decoder.process_with_pulse(input, &mut [output], p),
                                    None => decoder.process(input, &mut [output]),
                                }
                                .map_err(|e| e.map_error(map_err))?
                                {
                                    ProcessingResult::Complete { result } => result,
                                    ProcessingResult::NeedsMoreInput { .. } => {
                                        return Err(whereat::at!(JxlError::UnexpectedEof(
                                            "JXL: insufficient data for pixels".into(),
                                        )));
                                    }
                                };
                                if meta.should_clamp_f32(&hdr) {
                                    clamp_f32_buf(buf.as_bytes_mut());
                                }
                                let src = zenpixels::ByteStorage::as_bytes(&buf);
                                for y in 0..meta.height {
                                    let start = y as usize * meta.bytes_per_row;
                                    view.row_mut(y)
                                        .copy_from_slice(&src[start..start + meta.bytes_per_row]);
                                }
                                Ok(done)
                            }
                        } else {
                            let mut buf = alloc_pixel_storage(
                                meta.chosen.channel_type,
                                alloc_pref,
                                meta.buf_size,
                            )?;
                            let output = JxlOutputBuffer::new(
                                buf.as_bytes_mut(),
                                meta.height as usize,
                                meta.bytes_per_row,
                            );
                            let done = match match decode_pulse {
                                Some(p) => decoder.process_with_pulse(input, &mut [output], p),
                                None => decoder.process(input, &mut [output]),
                            }
                            .map_err(|e| e.map_error(map_err))?
                            {
                                ProcessingResult::Complete { result } => result,
                                ProcessingResult::NeedsMoreInput { .. } => {
                                    return Err(whereat::at!(JxlError::UnexpectedEof(
                                        "JXL: insufficient data for pixels".into(),
                                    )));
                                }
                            };
                            if meta.should_clamp_f32(&hdr) {
                                clamp_f32_buf(buf.as_bytes_mut());
                            }
                            let mut pixels = adopt_pixels(
                                buf,
                                meta.width,
                                meta.height,
                                meta.bytes_per_row,
                                meta.spec.clone(),
                            )?
                            .with_origin(meta.origin.clone())
                            .with_hdr(hdr);
                            crate::decode::measure_integer_depth(&mut pixels);
                            sink.push_rows(BatchMeta::final_rows(0), pixels.as_view())
                                .map_err(|e| whereat::at!(JxlError::Sink(e)))?;
                            Ok(done)
                        }
                    };

                let finish_direct = |final_decoder: jxl::api::JxlDecoder<
                    jxl::api::states::WithImageInfo,
                >,
                                     input: &mut &[u8],
                                     meta: crate::decode::DecodedHeaderMeta,
                                     sink: &mut dyn zencodec::decode::DecodeRowSink,
                                     finalize_stop: Option<&dyn Stop>|
                 -> Result<OutputInfo, At<JxlError>> {
                    // Drain trailing boxes so stop/limit errors surface consistently.
                    let trailing = match finalize_stop {
                        Some(s) => final_decoder
                            .process_with_pulse(input, &jxl::api::StopOnly::borrowed(s)),
                        None => final_decoder.process(input),
                    };
                    match trailing {
                        Ok(_) => {}
                        Err(error)
                            if error.error().stop_reason().is_some()
                                || error.error().kind() == jxl::api::ErrorClass::LimitExceeded =>
                        {
                            return Err(error.map_error(map_err));
                        }
                        Err(_) => {}
                    }
                    if let Some(stop) = &stop_arc {
                        stop.check()
                            .map_err(|reason| whereat::at!(JxlError::Cancelled(reason)))?;
                    }
                    if let Some(stop) = finalize_stop {
                        stop.check()
                            .map_err(|reason| whereat::at!(JxlError::Cancelled(reason)))?;
                    }
                    sink.finish().map_err(|e| whereat::at!(JxlError::Sink(e)))?;

                    let applied =
                        still_output_orientation(self.orientation, meta.intrinsic_orientation);
                    let has_alpha = meta.spec.layout().order().has_alpha_slot();
                    Ok(OutputInfo::full_decode(meta.width, meta.height, meta.spec)
                        .with_alpha(has_alpha)
                        .with_orientation_applied(applied))
                };

                if let Some(pulse) = report_pulse {
                    use zencodec::how_far::{Complete, PhaseSpec, Report, Stages, Total};
                    let (stages, [header_k, decode_k, finalize_k]) = Stages::define(
                        pulse,
                        [
                            PhaseSpec::new("header", 1, Total::Exact(1)),
                            PhaseSpec::new("decode", 18, Total::Unknown).units("group passes"),
                            PhaseSpec::new("finalize", 1, Total::Exact(1)),
                        ],
                    );
                    return stages.complete_with_classified(is_jxl_stop, |stages| {
                        let (decoder, meta) = stages.begin(header_k).complete_with_classified(
                            is_jxl_stop,
                            |stage| {
                                let mut decoder = read_header_with_stop(
                                    &mut input,
                                    make_options,
                                    Some(admission),
                                    Some(stage),
                                )?;
                                let meta = configure_decoder_header(
                                    &mut decoder,
                                    preferred,
                                    native_limits.as_ref(),
                                    cms.has_cms(),
                                    true,
                                )?;
                                stage.advance(1);
                                Ok((decoder, meta))
                            },
                        )?;
                        let final_decoder = stages
                            .begin(decode_k)
                            .complete_with_classified(is_jxl_stop, |stage| {
                                decode_direct(decoder, &mut input, &meta, sink, Some(stage))
                            })?;
                        stages
                            .begin(finalize_k)
                            .complete_with_classified(is_jxl_stop, |stage| {
                                let info = finish_direct(
                                    final_decoder,
                                    &mut input,
                                    meta,
                                    sink,
                                    Some(stage),
                                )?;
                                stage.advance(1);
                                Ok(info)
                            })
                    });
                }

                let mut decoder =
                    read_header_with_stop(&mut input, make_options, Some(admission), None)?;
                let meta = configure_decoder_header(
                    &mut decoder,
                    preferred,
                    native_limits.as_ref(),
                    cms.has_cms(),
                    true,
                )?;
                let final_decoder = decode_direct(decoder, &mut input, &meta, sink, None)?;
                return finish_direct(final_decoder, &mut input, meta, sink, None);
            }

            // Forwarding sinks (`!prefers_direct_write()`), extra orientation
            // transforms, or HDR gain-map reconstruction: decode once via the
            // shared native decoder and lend the completed view via `push_rows`.
            let orientation_hint = self.orientation;
            let dec = JxlDecoder {
                data,
                limits: self.limits,
                policy: self.policy,
                pulse: self.pulse,
                max_still_codestream_level: self.max_still_codestream_level,
                preferred: preferred.to_vec(),
                extract_gain_map: self.extract_gain_map,
                gain_map_render: self.gain_map_render,
                orientation: orientation_hint,
                cms: self.cms,
            };
            let (output, intrinsic_orientation) = dec.decode_inner()?;
            let ps = output.pixels();
            let desc = ps.format().clone();
            let w = ps.width();
            let h = ps.height();
            sink.begin(w, h, desc.clone())
                .map_err(|e| whereat::at!(JxlError::Sink(e)))?;
            sink.push_rows(BatchMeta::final_rows(0), ps)
                .map_err(|e| whereat::at!(JxlError::Sink(e)))?;
            sink.finish().map_err(|e| whereat::at!(JxlError::Sink(e)))?;
            let applied = still_output_orientation(orientation_hint, intrinsic_orientation);
            Ok(OutputInfo::full_decode(w, h, desc.clone())
                .with_alpha(desc.layout().order().has_alpha_slot())
                .with_orientation_applied(applied))
        })()
        .map_err(zencodec::CodecError::of)
    }

    /// Native incremental (sans-I/O) decode backed directly by
    /// [`jxl::api::low_level::JxlDecoderInner`].
    fn dyn_incremental_decoder(
        self,
        preferred: &[PixelFormat],
    ) -> Result<
        alloc::boxed::Box<zencodec::decode::DynIncrementalDecoder>,
        zencodec::decode::BoxedError,
    > {
        Ok(zencodec::decode::erase_incremental(
            self.incremental_decoder(preferred),
        ))
    }

    fn animation_frame_decoder(
        self,
        data: Cow<'a, [u8]>,
        preferred: &[PixelFormat],
    ) -> Result<JxlAnimationFrameDecoder, At<zencodec::CodecError>> {
        (move || -> Result<JxlAnimationFrameDecoder, At<JxlError>> {
            if !self.policy.resolve_animation(true) {
                return Err(whereat::at!(JxlError::UnsupportedOperation(
                    UnsupportedOperation::AnimationDecode,
                )));
            }
            let mode = CodestreamAdmission::Animation(self.animation_frame_headers);
            let admission = HeaderAdmission {
                mode,
                limits: self.limits.as_ref(),
                orientation: self.orientation,
            };
            let stop = self
                .pulse
                .clone()
                .map(|pulse| Arc::new(pulse) as Arc<dyn Stop>);
            // Populate info() and loop_count() without starting frame-header discovery.
            let (info, _, loop_count) = probe_output_with_cms_and_loops(
                &data,
                Self::decoder_adjust_orientation(self.orientation),
                Some(admission),
                stop,
                &self.cms,
            )?;
            let image_info =
                Self::report_probe_for_hint(Self::jxl_info_to_image_info(&info), self.orientation);
            let image_info = Arc::new(Self::apply_policy(image_info, &self.policy));
            Ok(JxlAnimationFrameDecoder::new(
                data.into_owned(),
                self.limits,
                self.policy,
                self.pulse,
                preferred.to_vec(),
                mode,
                self.orientation,
                self.cms,
                image_info,
                loop_count,
                self.start_frame_index,
            ))
        })()
        .map_err(zencodec::CodecError::of)
    }
}

// ── JxlDecoder ──────────────────────────────────────────────────────

/// Single-image JPEG XL decoder.
pub struct JxlDecoder<'a> {
    data: Cow<'a, [u8]>,
    limits: Option<ResourceLimits>,
    policy: DecodePolicy,
    pulse: Option<zencodec::SharedPulse>,
    max_still_codestream_level: JxlCodestreamLevel,
    preferred: Vec<PixelFormat>,
    extract_gain_map: bool,
    gain_map_render: zencodec::gainmap::GainMapRender,
    /// Orientation handling inherited from the [`JxlDecodeJob`].
    orientation: OrientationHint,
    cms: CmsProvider,
}

impl JxlDecoder<'_> {
    fn decode_inner(self) -> Result<(DecodeOutput, u8), At<JxlError>> {
        let native_limits = JxlDecodeJob::to_native_limits(&self.limits);
        let parallel = policy_to_parallel(&self.limits);
        let alloc_pref = self
            .limits
            .as_ref()
            .map(|l| l.prefer_fallible_allocations)
            .unwrap_or_default();
        let reject_progressive = !self.policy.resolve_progressive(true);
        let adjust_orientation = JxlDecodeJob::decoder_adjust_orientation(self.orientation);
        // A subsampled gain map lives on the stored base image's grid.
        // Apply the caller's combined transform to the reconstructed pixels.
        let reconstruct_in_stored_order = cfg!(feature = "reconstruct-hdr")
            && matches!(
                self.gain_map_render,
                zencodec::gainmap::GainMapRender::ReconstructHdr { .. }
            );
        let (surface_components, reconstruct_target): (bool, Option<Option<f32>>) =
            match self.gain_map_render {
                zencodec::gainmap::GainMapRender::BaseOnly => (false, None),
                zencodec::gainmap::GainMapRender::Components => (true, None),
                #[cfg(feature = "reconstruct-hdr")]
                zencodec::gainmap::GainMapRender::ReconstructHdr { target_headroom } => {
                    (false, Some(target_headroom))
                }
                #[cfg(not(feature = "reconstruct-hdr"))]
                zencodec::gainmap::GainMapRender::ReconstructHdr { .. } => (true, None),
                _ => {
                    return Err(whereat::at!(JxlError::InvalidInput(
                        "unrecognized GainMapRender mode".into()
                    )));
                }
            };
        #[cfg(not(feature = "reconstruct-hdr"))]
        let _ = reconstruct_target;

        let finalize_output = |result: crate::decode::JxlDecodeOutput,
                               stop_for_sub: Option<Arc<dyn Stop>>,
                               step_stop: Option<&dyn Stop>|
         -> Result<(DecodeOutput, u8), At<JxlError>> {
            let intrinsic_orientation = result.info.intrinsic_orientation;
            let mut info = JxlDecodeJob::apply_policy(
                JxlDecodeJob::jxl_info_to_image_info(&result.info),
                &self.policy,
            );
            info = apply_gain_map_presence(info, result.gain_map.as_ref(), true);
            let pixels = result.pixels;

            #[cfg(feature = "reconstruct-hdr")]
            let (pixels, info) = match (reconstruct_target, result.gain_map.as_ref()) {
                (Some(target), Some(gm)) => {
                    let stop_ref: &dyn Stop = match (step_stop, &stop_for_sub) {
                        (Some(s), _) => s,
                        (None, Some(s)) => &**s,
                        (None, None) => &enough::Unstoppable,
                    };
                    reconstruct_hdr_base(
                        pixels,
                        info,
                        gm,
                        target,
                        &self.preferred,
                        native_limits.as_ref(),
                        parallel,
                        stop_ref,
                        alloc_pref,
                        &self.cms,
                    )?
                }
                _ => (pixels, info),
            };

            let hint = if reconstruct_in_stored_order && adjust_orientation {
                OrientationHint::ExactTransform(still_output_orientation(
                    self.orientation,
                    intrinsic_orientation,
                ))
            } else {
                self.orientation
            };
            let (pixels, info) = JxlDecodeJob::apply_orientation_to_pixels(pixels, info, hint)?;

            let mut details = DecodeDetails::new(info);
            details.source_encoding = Some(Box::new(result.info));
            if (self.extract_gain_map || surface_components)
                && let Some(gm) = result.gain_map
            {
                attach_gain_map_extras(
                    &mut details,
                    gm,
                    surface_components,
                    native_limits.as_ref(),
                    parallel,
                    stop_for_sub,
                    step_stop,
                    alloc_pref,
                    &self.cms,
                )?;
            }
            Ok((
                DecodeOutput::from_parts(pixels, details),
                intrinsic_orientation,
            ))
        };

        let admission = HeaderAdmission {
            mode: CodestreamAdmission::Still(self.max_still_codestream_level),
            limits: self.limits.as_ref(),
            orientation: self.orientation,
        };

        if let Some(pulse) = self
            .pulse
            .as_ref()
            .map(|p| p as &dyn zencodec::Pulse)
            .filter(|p| zencodec::how_far::Report::may_report(*p))
        {
            use zencodec::how_far::{Complete, PhaseSpec, Report, Stages, Total};
            let cms = &self.cms;
            let make_options = || {
                let mut options = JxlDecoderOptions::default()
                    .with_adjust_orientation(adjust_orientation && !reconstruct_in_stored_order)
                    .with_reject_progressive(reject_progressive);
                cms.apply(&mut options);
                if let Some(p) = parallel {
                    options = options.with_parallel(p);
                }
                options
            };
            let mut input: &[u8] = &self.data;
            let (stages, [header_k, decode_k, finalize_k]) = Stages::define(
                pulse,
                [
                    PhaseSpec::new("header", 1, Total::Exact(1)),
                    PhaseSpec::new("decode", 18, Total::Unknown).units("group passes"),
                    PhaseSpec::new("finalize", 1, Total::Exact(1)),
                ],
            );
            return stages.complete_with_classified(is_jxl_stop, |stages| {
                let (decoder, meta) =
                    stages
                        .begin(header_k)
                        .complete_with_classified(is_jxl_stop, |stage| {
                            let (decoder, meta) = read_decode_header(
                                &mut input,
                                make_options,
                                Some(admission),
                                Some(stage),
                                &self.preferred,
                                native_limits.as_ref(),
                                cms.has_cms(),
                            )?;
                            stage.advance(1);
                            Ok((decoder, meta))
                        })?;
                let (buf, final_decoder) =
                    stages
                        .begin(decode_k)
                        .complete_with_classified(is_jxl_stop, |stage| {
                            decode_frame_to_storage(
                                decoder,
                                &mut input,
                                &meta,
                                alloc_pref,
                                None,
                                Some(stage),
                            )
                        })?;
                stages
                    .begin(finalize_k)
                    .complete_with_classified(is_jxl_stop, |stage| {
                        let base_opts = make_options();
                        let trailing_options = jxl::api::JxlDecoderOptions::default()
                            .with_scan_frames_only(true)
                            .with_limits(base_opts.limits().clone())
                            .with_pulse(base_opts.pulse().clone())
                            .with_adjust_orientation(base_opts.adjust_orientation());
                        let result = finish_decoded_frame(
                            final_decoder,
                            &mut input,
                            Some((&self.data, trailing_options)),
                            buf,
                            meta,
                            None,
                            Some(stage),
                        )?;
                        let out = finalize_output(result, None, Some(stage))?;
                        stage.advance(1);
                        Ok(out)
                    })
            });
        }

        let stop_arc: Option<Arc<dyn Stop>> = self.pulse.map(|p| Arc::new(p) as Arc<dyn Stop>);
        let stop_for_sub = stop_arc.clone();
        let result = decode_with_still_admission_and_cms(
            &self.data,
            native_limits.as_ref(),
            &self.preferred,
            parallel,
            stop_arc,
            None,
            adjust_orientation && !reconstruct_in_stored_order,
            reject_progressive,
            alloc_pref,
            Some(admission),
            &self.cms,
        )?;
        finalize_output(result, stop_for_sub, None)
    }
}

impl zencodec::decode::Decode for JxlDecoder<'_> {
    type Error = At<zencodec::CodecError>;

    fn decode(self) -> Result<DecodeOutput, At<zencodec::CodecError>> {
        self.decode_inner()
            .map(|(output, _)| output)
            .map_err(zencodec::CodecError::of)
    }
}

// ── JxlAnimationFrameDecoder ──────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::JxlDecoderConfig;
    use zencodec::OrientationHint;
    use zencodec::decode::{DecodeJob as _, DecoderConfig as _};

    #[test]
    fn decoder_job_preserves_explicit_decode_options() {
        let config = core::hint::black_box(JxlDecoderConfig::new());
        config.validate().unwrap();

        let job = config
            .job()
            .with_extract_gain_map(core::hint::black_box(true))
            .with_orientation(core::hint::black_box(OrientationHint::Correct))
            .with_start_frame_index(core::hint::black_box(2));
        assert!(job.extract_gain_map);
        assert_eq!(job.orientation, OrientationHint::Correct);
        assert_eq!(job.start_frame_index, 2);
    }
}
